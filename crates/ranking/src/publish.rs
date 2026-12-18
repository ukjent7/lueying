//! 唯一候选发布器。
//!
//! 蓝图第十三章:召回模块只提供候选与证据,排序器决定候选之间的竞争,发布器
//! 决定用户实际看到的顺序。本模块是唯一出口——无模型、模型成功、模型超时回退、
//! 近期选择与预测都调用同一个 [`publish`],不存在第二套发布规则。
//!
//! 发布器是纯函数:相同输入必须得到相同输出;排序分相同时依次比较原始召回
//! 顺序、消费范围、规范文字与 [`CandidateId`],不依赖 `HashMap` 的迭代顺序。
//!
//! # 默认预算(蓝图 13.3)
//!
//! * 竞争性拼接整句最多 5 条,同一近似家族最多 2 条;
//! * 可靠三音节以上前缀最多 4 条,可靠双音节前缀最多 4 条;
//! * 首轮单字最多 10 条;
//! * 首页英文静态补全按输入意图限 0 / 1 / 3 条;
//! * 普通发布名单最多 128 条。
//!
//! 超出整句预算的候选进入 [`Publication::hidden`],不再进入普通翻页列表;
//! 超出阶梯组预算的前缀/单字仍作为「其他有效候选」发布,不会因为分组上限
//! 而变得不可选。

use std::collections::{BTreeMap, BTreeSet};

use crate::candidate::{
    Candidate, CandidateId, CandidatePool, Coverage, Language, ReadingKind, Source,
};
use crate::family;
use crate::intent::InputIntent;
use crate::policy::{PROMOTE_LEVEL, Placement, PublishRefusal};

/// 排序后的候选引用。`score` 只用于群组内部的稳定次序与并列裁决。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct RankedCandidate {
    pub id: CandidateId,
    pub score: f64,
}

/// 发布位置理由。与 [`Publication::placements`] 一一对应。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum PlacementReason {
    /// 用户明确置顶(含置顶动作)。
    Pinned,
    /// 可越过普通首位的显式快捷触发。
    QuickLead,
    /// 保留可信中文首位的显式快捷触发。
    QuickAfterHead,
    /// 用户自定义精确短语。
    Custom,
    /// 词典/上文/学习硬锁的普通候选。
    Locked,
    /// 入选的组合整句。
    Composition,
    /// 英文整词或英文补全。
    English,
    /// 完整整词与其它完整候选。
    Whole,
    /// 可靠前缀。
    ReliablePrefix,
    /// 首轮单字。
    SingleChar,
    /// 依赖其他候选的装饰(表情)。
    Decoration,
    /// 动作入口。
    Action,
    /// 其他有效候选。
    Other,
}

/// 发布预算。条数一律按绝对值计算,与用户页大小无关(蓝图 13.7)。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PublishPolicy {
    /// 当前输入的语言意图;只影响英文候选的首屏安排。
    pub intent: InputIntent,
    /// 普通发布名单上限。
    pub max_published: usize,
    /// 竞争性组合整句上限。
    pub max_compositions: usize,
    /// 同一近似整句家族上限。
    pub max_family: usize,
    /// 可靠长前缀(三音节以上)上限。
    pub max_long_prefixes: usize,
    /// 可靠双音节前缀上限。
    pub max_short_prefixes: usize,
    /// 首轮单字上限。
    pub max_singles: usize,
    /// 英文静态补全的发布上限(所有页合计)。
    pub max_english_static: usize,
    /// 中文高置信时首页允许的英文静态补全条数。
    pub english_first_page_chinese: usize,
    /// 混合意图时首页允许的英文静态补全条数。
    pub english_first_page_mixed: usize,
    /// 英文高置信时首页允许的英文静态补全条数。
    pub english_first_page_english: usize,
}

impl Default for PublishPolicy {
    fn default() -> Self {
        Self {
            intent: InputIntent::Unknown,
            max_published: 128,
            max_compositions: 5,
            max_family: 2,
            max_long_prefixes: 4,
            max_short_prefixes: 4,
            max_singles: 10,
            max_english_static: 4,
            english_first_page_chinese: 0,
            english_first_page_mixed: 1,
            english_first_page_english: 3,
        }
    }
}

impl PublishPolicy {
    /// 指定输入意图。
    pub fn with_intent(mut self, intent: InputIntent) -> Self {
        self.intent = intent;
        self
    }

    /// 首页允许的英文静态补全条数。
    fn english_first_page(&self) -> usize {
        match self.intent {
            InputIntent::Chinese => self.english_first_page_chinese,
            InputIntent::Mixed => self.english_first_page_mixed,
            InputIntent::English => self.english_first_page_english,
            // 无可信中文证据:英文正常竞争,不额外限制首屏。
            InputIntent::Unknown => usize::MAX,
        }
    }
}

/// 一次发布请求。`ranked` 是排序器给出的候选顺序,可以只包含候选池的子集。
pub struct PublishRequest<'a> {
    pub pool: &'a CandidatePool,
    pub ranked: &'a [RankedCandidate],
    pub page_size: usize,
    pub policy: &'a PublishPolicy,
}

/// 一个候选在发布器里的精确归属桶。
///
/// 这是诊断词汇,不参与线上发布决策:每个候选只会落在一个桶里——要么进入
/// 某个展示分组(`Pinned`..`Deferred`),要么因为某条预算/去重规则隐藏。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum PublishBucket {
    Pinned,
    QuickLead,
    QuickAfter,
    Custom,
    Action,
    EnglishLead,
    EnglishAfterHead,
    EnglishTail,
    Complete,
    Whole,
    PrefixGroup,
    SingleGroup,
    Other,
    Overflow,
    Deferred,
    Decoration,
    HiddenCompositionBudget,
    HiddenFamilyBudget,
    HiddenDuplicateText,
    HiddenEnglishPrefixBudget,
    HiddenDecorationBase,
    HiddenMaxPublishedTruncated,
    NotInPool,
}

impl PublishBucket {
    /// 稳定的诊断标签,不含任何用户文本。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pinned => "pinned",
            Self::QuickLead => "quick_lead",
            Self::QuickAfter => "quick_after",
            Self::Custom => "custom",
            Self::Action => "action",
            Self::EnglishLead => "english_lead",
            Self::EnglishAfterHead => "english_after_head",
            Self::EnglishTail => "english_tail",
            Self::Complete => "complete",
            Self::Whole => "whole",
            Self::PrefixGroup => "prefix_group",
            Self::SingleGroup => "single_group",
            Self::Other => "other",
            Self::Overflow => "overflow",
            Self::Deferred => "deferred",
            Self::Decoration => "decoration",
            Self::HiddenCompositionBudget => "hidden_composition_budget",
            Self::HiddenFamilyBudget => "hidden_family_budget",
            Self::HiddenDuplicateText => "hidden_duplicate_text",
            Self::HiddenEnglishPrefixBudget => "hidden_english_prefix_budget",
            Self::HiddenDecorationBase => "hidden_decoration_base",
            Self::HiddenMaxPublishedTruncated => "hidden_max_published_truncated",
            Self::NotInPool => "not_in_pool",
        }
    }
}

/// 离线发布反事实方案。`P0Baseline` 与线上 [`publish`] 逐位等价。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum PublishCounterfactual {
    /// 当前线上发布行为(含放行合格纠错组合整句)。
    P0Baseline,
    P1RelaxCompositions,
    P2RelaxFamily,
    /// 对照组:复现旧版「拦截全部纠错组合整句」的行为。
    P3LegacyDeferCorrection,
    /// 在 P0 之上额外放行次级读法。
    P3bAllowWeakerQualified,
    /// 在 P0 之上放开整句与家族预算。
    P3cRelaxCompositionBudgets,
    P4DeferredBeforeOther,
    P5RelaxMaxPublished,
}

impl PublishCounterfactual {
    /// 全部反事实,顺序固定。
    pub const ALL: [Self; 8] = [
        Self::P0Baseline,
        Self::P1RelaxCompositions,
        Self::P2RelaxFamily,
        Self::P3LegacyDeferCorrection,
        Self::P3bAllowWeakerQualified,
        Self::P3cRelaxCompositionBudgets,
        Self::P4DeferredBeforeOther,
        Self::P5RelaxMaxPublished,
    ];

    /// 稳定的诊断标签。
    pub fn as_str(self) -> &'static str {
        match self {
            Self::P0Baseline => "P0Baseline",
            Self::P1RelaxCompositions => "P1RelaxCompositions",
            Self::P2RelaxFamily => "P2RelaxFamily",
            Self::P3LegacyDeferCorrection => "P3LegacyDeferCorrection",
            Self::P3bAllowWeakerQualified => "P3bAllowWeakerQualified",
            Self::P3cRelaxCompositionBudgets => "P3cRelaxCompositionBudgets",
            Self::P4DeferredBeforeOther => "P4DeferredBeforeOther",
            Self::P5RelaxMaxPublished => "P5RelaxMaxPublished",
        }
    }
}

/// 一个 gold 在发布链路上的逐例审计结果。
#[derive(Clone, Debug)]
pub struct GoldPublishAudit {
    pub in_pool: bool,
    /// gold 在 `request.ranked` 中最靠前的位置。
    pub best_pre_rank: Option<usize>,
    /// `P0Baseline` 发布后的首次命中位置。
    pub published_rank: Option<usize>,
    /// gold 最靠前候选在 `P0Baseline` 中落入的精确桶/隐藏原因。
    pub bucket: PublishBucket,
    pub counts_as_composition: bool,
    pub composition_qualified: bool,
    pub is_correction: bool,
    pub is_completion: bool,
    pub is_weaker: bool,
    pub needs_clause_prefix: bool,
    pub consumes_all: bool,
    pub single_char_ratio_fail: bool,
    pub counterfactual_ranks: [(PublishCounterfactual, Option<usize>); 8],
    /// 若 `P0Baseline` 首选就是 gold,该反事实下首选是否依然是 gold;
    /// `P0Baseline` 首选不是 gold 时恒为 `true`。
    pub counterfactual_p0_top1_kept: [(PublishCounterfactual, bool); 8],
}

/// 发布结果。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Publication {
    /// 面向上屏与翻页的候选,按展示顺序。
    pub ids: Vec<CandidateId>,
    /// 每条发布候选的位置理由。
    pub placements: Vec<PlacementReason>,
    /// 未进入普通翻页列表的候选(组合整句预算、家族预算等)。
    pub hidden: Vec<CandidateId>,
    /// 与 `hidden` 对齐的隐藏理由。
    pub hidden_reasons: Vec<crate::trace::LossReason>,
}

impl Publication {
    /// 按 ID 查位置理由。
    pub fn placement(&self, id: CandidateId) -> Option<PlacementReason> {
        self.ids
            .iter()
            .position(|&published| published == id)
            .map(|index| self.placements[index])
    }
}

/// 候选在发布器里的**精确身份**:池内序号 + 规范文字 + 消费跨度。
///
/// 发布器按文字占位去重(同一文字的更低优先级变体不重复占位),追踪必须按
/// 精确身份区分:同一文字可能有整句、前缀、补全三种消费跨度,只按文字索引会
/// 把它们错误合并成一条,首损归因与混输消融因此找不到真正被隐藏的那条。
#[derive(Clone, Debug, Eq, PartialEq, Hash)]
pub struct CandidateKey {
    /// 当前池版本内的序号。
    pub id: CandidateId,
    /// 规范展示文字。
    pub text: String,
    /// 覆盖类型(整句、前缀、预测、命令)。
    pub coverage: Coverage,
    /// 原始击键上的消费终点。
    pub raw_end: usize,
    /// 方案展开后的查询串上的消费终点。
    pub query_end: usize,
    /// 消费的音节数。
    pub consumed_units: usize,
}

impl CandidateKey {
    /// 从候选取只读身份。只克隆文字,不改候选。
    pub fn of(candidate: &Candidate) -> Self {
        Self {
            id: candidate.id,
            text: candidate.text.clone(),
            coverage: candidate.coverage.kind,
            raw_end: candidate.coverage.raw_end,
            query_end: candidate.coverage.query_end,
            consumed_units: candidate.coverage.consumed_units,
        }
    }

    /// 文字与消费跨度是否一致(忽略池内序号)。
    ///
    /// `false` 就是「同文异消费」:两条候选不能被当成同一条。
    pub fn same_shape(&self, other: &Self) -> bool {
        self.text == other.text
            && self.coverage == other.coverage
            && self.raw_end == other.raw_end
            && self.query_end == other.query_end
            && self.consumed_units == other.consumed_units
    }
}

/// 一条候选在本次发布里的结果类别。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum PublishTraceOutcome {
    /// 进入发布名单,占据精选阶梯。
    Published,
    /// 进入发布名单,但被折叠到阶梯尾段(仍有资格上屏)。
    Folded(PublishRefusal),
    /// 未进入发布名单。
    Hidden(PublishRefusal),
}

impl PublishTraceOutcome {
    /// 本次结果的明确拒因:隐藏与折叠都必须有,已发布为 `None`。
    pub fn refusal(self) -> Option<PublishRefusal> {
        match self {
            Self::Published => None,
            Self::Folded(refusal) | Self::Hidden(refusal) => Some(refusal),
        }
    }

    /// 是否被隐藏(不在发布名单里)。
    pub fn is_hidden(self) -> bool {
        matches!(self, Self::Hidden(_))
    }

    /// 是否被折叠(仍在发布名单里,只是让出精选首段)。
    pub fn is_folded(self) -> bool {
        matches!(self, Self::Folded(_))
    }
}

/// 一条候选的只读发布追踪记录。
///
/// 每条记录都按 [`CandidateKey`] 精确索引:`keeper` 指出同文去重时真正抢到
/// 位置的那条候选的精确身份,`family` 给出家族预算的锚点与名额,`loss` 与
/// [`Publication::hidden`] 逐条对齐。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PublishTraceRecord {
    /// 本条候选的精确身份。
    pub key: CandidateKey,
    /// 发布器内部桶(诊断词汇,不参与线上决策)。
    pub bucket: PublishBucket,
    /// 已发布 / 折叠 / 隐藏。
    pub outcome: PublishTraceOutcome,
    /// 发布名单里的最终位置;折叠记录也有位置,隐藏记录为 `None`。
    pub position: Option<usize>,
    /// 发布位置理由;隐藏记录为 `None`。
    pub placement: Option<PlacementReason>,
    /// 与 [`Publication::hidden_reasons`] 对齐的丢因;只有隐藏记录有值。
    pub loss: Option<crate::trace::LossReason>,
    /// 同文去重时第一个占位的候选身份;同文异消费因此不会被错误合并。
    pub keeper: Option<CandidateKey>,
    /// 家族预算判定(锚点身份 + 已用名额 + 上限)。
    pub family: Option<family::FamilyBudgetCheck>,
}

impl PublishTraceRecord {
    /// 本条记录是否有明确拒因。被隐藏/折叠的候选必须为 `true`。
    pub fn has_refusal(&self) -> bool {
        self.outcome.refusal().is_some()
    }
}

/// 一次发布的只读追踪。
///
/// 只在显式调用 [`publish_traced`] 时构建:关闭追踪时发布器不建任何记录结构,
/// 也不进入任何记录分支,发布名单与隐藏名单逐位不变。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct PublishTrace {
    /// 本次发布使用的输入意图(英文首屏预算的依据)。
    pub intent: InputIntent,
    records: Vec<PublishTraceRecord>,
}

impl PublishTrace {
    /// 全部记录:发布名单按展示顺序在前,隐藏名单按丢因顺序在后。
    pub fn records(&self) -> &[PublishTraceRecord] {
        &self.records
    }

    /// 记录条数。
    pub fn len(&self) -> usize {
        self.records.len()
    }

    /// 没有任何记录。
    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// 按池内序号取记录(一次发布里每个 ID 至多一条)。
    pub fn record(&self, id: CandidateId) -> Option<&PublishTraceRecord> {
        self.records.iter().find(|record| record.key.id == id)
    }

    /// 按精确身份取记录:同文异消费不会互相命中。
    pub fn record_of(&self, key: &CandidateKey) -> Option<&PublishTraceRecord> {
        self.records.iter().find(|record| record.key == *key)
    }

    /// 同一文字的全部身份记录(不做文字级合并)。
    pub fn records_of_text<'a>(
        &'a self,
        text: &'a str,
    ) -> impl Iterator<Item = &'a PublishTraceRecord> {
        self.records
            .iter()
            .filter(move |record| record.key.text == text)
    }

    /// 进入发布名单且没有被折叠的记录。
    pub fn published(&self) -> impl Iterator<Item = &PublishTraceRecord> {
        self.records
            .iter()
            .filter(|record| record.outcome == PublishTraceOutcome::Published)
    }

    /// 被折叠到阶梯尾段的记录。
    pub fn folded(&self) -> impl Iterator<Item = &PublishTraceRecord> {
        self.records
            .iter()
            .filter(|record| record.outcome.is_folded())
    }

    /// 被隐藏的记录。
    pub fn hidden(&self) -> impl Iterator<Item = &PublishTraceRecord> {
        self.records
            .iter()
            .filter(|record| record.outcome.is_hidden())
    }

    /// 有家族预算判定的记录。
    pub fn family_checks(
        &self,
    ) -> impl Iterator<Item = (&PublishTraceRecord, &family::FamilyBudgetCheck)> {
        self.records
            .iter()
            .filter_map(|record| record.family.as_ref().map(|check| (record, check)))
    }
}

/// 带只读追踪的发布结果。`publication` 与 [`publish`] 的输出逐位一致。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct TracedPublication {
    /// 与 [`publish`] 逐位相同的发布结果。
    pub publication: Publication,
    /// 按精确身份索引的拒因记录。
    pub trace: PublishTrace,
}

/// 追踪细节:只在追踪开启时写入;关闭时是一次 `Option` 判空,不产生堆分配。
struct TraceDetails {
    enabled: bool,
    /// 文字 → 第一个占位者的精确身份。
    keepers: BTreeMap<String, CandidateKey>,
    /// 每条候选的补充细节(折叠原因、同文赢家、家族判定)。
    details: BTreeMap<CandidateId, TraceDetail>,
}

#[derive(Default)]
struct TraceDetail {
    keeper: Option<CandidateKey>,
    family: Option<family::FamilyBudgetCheck>,
    fold: Option<PublishRefusal>,
}

impl TraceDetails {
    fn new(enabled: bool) -> Self {
        if enabled {
            note_trace_build();
        }
        Self {
            enabled,
            keepers: BTreeMap::new(),
            details: BTreeMap::new(),
        }
    }

    /// 文字占位:返回本次是否首次占位。
    ///
    /// 关闭追踪时这就是原本的 `published_texts.insert`,行为与分配完全相同;
    /// 开启时额外记下第一个占位者的精确身份,供同文去重回溯。
    fn claim(&mut self, published_texts: &mut BTreeSet<String>, candidate: &Candidate) -> bool {
        let first = published_texts.insert(candidate.text.clone());
        if self.enabled {
            let key = CandidateKey::of(candidate);
            self.keepers.entry(candidate.text.clone()).or_insert(key);
        }
        first
    }

    fn entry(&mut self, id: CandidateId) -> &mut TraceDetail {
        self.details.entry(id).or_default()
    }

    /// 同文去重:记下真正抢到位置的候选身份。
    fn duplicate(&mut self, id: CandidateId, text: &str) {
        if !self.enabled {
            return;
        }
        if let Some(keeper) = self.keepers.get(text).cloned() {
            self.entry(id).keeper = Some(keeper);
        }
    }

    /// 折叠原因(仍在发布名单里,只是让出精选首段)。
    fn fold(&mut self, id: CandidateId, refusal: PublishRefusal) {
        if !self.enabled {
            return;
        }
        self.entry(id).fold = Some(refusal);
    }

    /// 家族预算判定:锚点、已用名额、上限与是否让入。
    fn family(
        &mut self,
        id: CandidateId,
        anchor: &Candidate,
        selected: usize,
        cap: usize,
        admitted: bool,
    ) {
        if !self.enabled {
            return;
        }
        let check = family::FamilyBudgetCheck {
            anchor: family::FamilyIdentity::of(anchor),
            selected,
            cap,
            admitted,
        };
        self.entry(id).family = Some(check);
    }

    /// 把运行期细节落成按精确身份索引的记录。
    #[allow(clippy::too_many_arguments)]
    fn write_into(
        &mut self,
        trace: &mut PublishTrace,
        intent: InputIntent,
        pool: &CandidatePool,
        order: &[CandidateId],
        placements: &[PlacementReason],
        hidden: &[CandidateId],
        hidden_reasons: &[crate::trace::LossReason],
        buckets: &BTreeMap<CandidateId, PublishBucket>,
    ) {
        trace.intent = intent;
        trace.records.clear();
        trace.records.reserve(order.len() + hidden.len());
        for (position, &id) in order.iter().enumerate() {
            let Some(candidate) = pool.get(id) else {
                continue;
            };
            let detail = self.details.remove(&id).unwrap_or_default();
            let outcome = match detail.fold {
                Some(refusal) => PublishTraceOutcome::Folded(refusal),
                None => PublishTraceOutcome::Published,
            };
            trace.records.push(PublishTraceRecord {
                key: CandidateKey::of(candidate),
                bucket: buckets
                    .get(&id)
                    .copied()
                    .unwrap_or(PublishBucket::NotInPool),
                outcome,
                position: Some(position),
                placement: placements.get(position).copied(),
                loss: None,
                keeper: detail.keeper,
                family: detail.family,
            });
        }
        for (&id, &reason) in hidden.iter().zip(hidden_reasons.iter()) {
            let Some(candidate) = pool.get(id) else {
                continue;
            };
            let detail = self.details.remove(&id).unwrap_or_default();
            let bucket = buckets
                .get(&id)
                .copied()
                .unwrap_or(PublishBucket::NotInPool);
            trace.records.push(PublishTraceRecord {
                key: CandidateKey::of(candidate),
                bucket,
                outcome: PublishTraceOutcome::Hidden(hidden_refusal(bucket, reason)),
                position: None,
                placement: None,
                loss: Some(reason),
                keeper: detail.keeper,
                family: detail.family,
            });
        }
        // 追踪结构本身不跨次复用:记录已落盘,运行期细节不再持有。
        self.details.clear();
        self.keepers.clear();
    }
}

/// 被隐藏候选的拒因:桶是主判据,丢因是兜底,绝不留下没有原因的隐藏记录。
fn hidden_refusal(bucket: PublishBucket, loss: crate::trace::LossReason) -> PublishRefusal {
    use crate::trace::LossReason;
    match bucket {
        PublishBucket::HiddenCompositionBudget => PublishRefusal::CompositionBudget,
        PublishBucket::HiddenFamilyBudget => PublishRefusal::FamilyBudget,
        PublishBucket::HiddenDuplicateText => PublishRefusal::DuplicateText,
        PublishBucket::HiddenEnglishPrefixBudget => PublishRefusal::EnglishStaticBudget,
        PublishBucket::HiddenDecorationBase => PublishRefusal::DecorationBaseMissing,
        PublishBucket::HiddenMaxPublishedTruncated => PublishRefusal::MaxPublishedTruncated,
        _ => match loss {
            LossReason::CompositionBudget => PublishRefusal::CompositionBudget,
            LossReason::FamilyBudget => PublishRefusal::FamilyBudget,
            LossReason::EnglishPrefixBudget => PublishRefusal::EnglishStaticBudget,
            _ => PublishRefusal::DuplicateText,
        },
    }
}

/// 内部发布选项。默认值与 [`PublishPolicy`] 的线上规则逐项相同;
/// 反事实只改这里,绝不复制第二套发布器。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
struct PublishOptions {
    max_compositions: Option<usize>,
    max_family: Option<usize>,
    max_published: Option<usize>,
    /// 复现旧版发布策略:合格纠错组合整句仍压到 `Deferred`。
    defer_correction_qualified: bool,
    allow_weaker_qualified: bool,
    deferred_before_other: bool,
}

impl PublishOptions {
    fn for_counterfactual(scheme: PublishCounterfactual) -> Self {
        match scheme {
            PublishCounterfactual::P0Baseline => Self::default(),
            PublishCounterfactual::P1RelaxCompositions => Self {
                max_compositions: Some(usize::MAX),
                ..Self::default()
            },
            PublishCounterfactual::P2RelaxFamily => Self {
                max_family: Some(usize::MAX),
                ..Self::default()
            },
            PublishCounterfactual::P3LegacyDeferCorrection => Self {
                defer_correction_qualified: true,
                ..Self::default()
            },
            PublishCounterfactual::P3bAllowWeakerQualified => Self {
                allow_weaker_qualified: true,
                ..Self::default()
            },
            PublishCounterfactual::P3cRelaxCompositionBudgets => Self {
                max_compositions: Some(usize::MAX),
                max_family: Some(usize::MAX),
                ..Self::default()
            },
            PublishCounterfactual::P4DeferredBeforeOther => Self {
                deferred_before_other: true,
                ..Self::default()
            },
            PublishCounterfactual::P5RelaxMaxPublished => Self {
                max_published: Some(usize::MAX),
                ..Self::default()
            },
        }
    }
}

struct PublishOutcome {
    publication: Publication,
    buckets: BTreeMap<CandidateId, PublishBucket>,
}

/// 唯一发布入口。相同输入必须得到相同输出。
pub fn publish(request: PublishRequest<'_>) -> Publication {
    publish_with_options(request, PublishOptions::default())
}

/// 与 [`publish`] 共用同一条执行代码,额外产出一份按精确身份索引的拒因记录。
///
/// 这是**只读**入口:发布名单、位置理由、隐藏名单与隐藏理由与 [`publish`]
/// 逐位一致,唯一区别是多一份 [`PublishTrace`]。首损归因与混输消融直接消费
/// 这份记录,不需要再复制一套发布规则。
pub fn publish_traced(request: PublishRequest<'_>) -> TracedPublication {
    let mut trace = PublishTrace::default();
    let outcome = publish_outcome_traced(request, PublishOptions::default(), Some(&mut trace));
    TracedPublication {
        publication: outcome.publication,
        trace,
    }
}

/// 与 [`publish`] 共用同一条执行代码;默认选项输出逐位一致。
fn publish_with_options(request: PublishRequest<'_>, options: PublishOptions) -> Publication {
    publish_outcome(request, options).publication
}

fn publish_outcome(request: PublishRequest<'_>, options: PublishOptions) -> PublishOutcome {
    publish_outcome_traced(request, options, None)
}

#[cfg(test)]
thread_local! {
    /// 追踪细节结构的构建次数。只用于证明关闭追踪时不进入任何记录分支。
    static TRACE_BUILDS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

#[cfg(test)]
fn note_trace_build() {
    TRACE_BUILDS.with(|builds| builds.set(builds.get().wrapping_add(1)));
}

#[cfg(not(test))]
fn note_trace_build() {}

/// 当前线程构建追踪结构的次数(只读诊断,仅测试使用)。
#[cfg(test)]
fn trace_builds() -> u64 {
    TRACE_BUILDS.with(std::cell::Cell::get)
}

/// 发布执行核心。`trace` 为 `None` 时不建任何追踪结构、不进入任何记录分支,
/// 发布结果与加追踪之前逐位相同。
fn publish_outcome_traced(
    request: PublishRequest<'_>,
    options: PublishOptions,
    mut trace: Option<&mut PublishTrace>,
) -> PublishOutcome {
    let pool = request.pool;
    let policy = request.policy;
    let max_compositions = options.max_compositions.unwrap_or(policy.max_compositions);
    let max_family = options.max_family.unwrap_or(policy.max_family);
    let max_published = options.max_published.unwrap_or(policy.max_published);
    let page_size = request.page_size.max(1);
    let mut buckets: BTreeMap<CandidateId, PublishBucket> = BTreeMap::new();
    let mut seen = vec![false; pool.len()];
    let mut entries: Vec<Entry<'_>> = Vec::with_capacity(request.ranked.len());
    for ranked in request.ranked {
        let Some(candidate) = pool.get(ranked.id) else {
            continue;
        };
        if seen[ranked.id.index()] {
            continue;
        }
        seen[ranked.id.index()] = true;
        entries.push(Entry {
            id: ranked.id,
            candidate,
            score: ranked.score,
            rank: entries.len(),
        });
    }
    let (decorations, decoration_ids) = collect_decorations(&entries);

    let mut pinned = Vec::new();
    let mut quick_lead = Vec::new();
    let mut quick_after = Vec::new();
    let mut custom = Vec::new();
    let mut actions = Vec::new();
    let mut english_lead = Vec::new();
    let mut english_after_head = Vec::new();
    let mut english_tail = Vec::new();
    let mut complete = Vec::new();
    let mut whole = Vec::new();
    let mut prefixes: Vec<Prefix> = Vec::new();
    let mut singles = Vec::new();
    let mut other = Vec::new();
    let mut overflow = Vec::new();
    let mut hidden: Vec<(CandidateId, crate::trace::LossReason)> = Vec::new();
    let mut selected_family: Vec<(CandidateId, usize)> = Vec::new();
    let mut published_texts: BTreeSet<String> = BTreeSet::new();
    // 关闭追踪时下面两个容器都是空结构:不分配堆,也不进入任何记录分支。
    let mut details = TraceDetails::new(trace.is_some());
    let mut deferred = Vec::new();
    let mut compositions = 0usize;
    let mut english_static = 0usize;

    use crate::trace::LossReason;

    for entry in &entries {
        if decoration_ids.contains(&entry.id) {
            continue;
        }
        let candidate = entry.candidate;
        match candidate.placement {
            Placement::Pinned => {
                buckets.insert(entry.id, PublishBucket::Pinned);
                pinned.push(entry.id);
                continue;
            }
            Placement::QuickPriority => {
                if candidate.eligibility.can_lead {
                    buckets.insert(entry.id, PublishBucket::QuickLead);
                    quick_lead.push(entry.id);
                } else {
                    buckets.insert(entry.id, PublishBucket::QuickAfter);
                    quick_after.push(entry.id);
                }
                continue;
            }
            Placement::CustomPriority => {
                buckets.insert(entry.id, PublishBucket::Custom);
                custom.push(entry.id);
                continue;
            }
            Placement::ActionSlot => {
                buckets.insert(entry.id, PublishBucket::Action);
                actions.push(entry.id);
                continue;
            }
            Placement::Competitive => {}
        }

        if is_english(candidate) {
            let static_prefix = is_static_english_prefix(candidate);
            let prefix = candidate.reading.kind == ReadingKind::EnglishPrefix;
            // 11.3:用户明确确认过的英文前缀是强抑制的例外,可以参与首屏;
            // 只有静态词表的补全才被压到尾段。
            let user_prefix = prefix && candidate.source == Source::EnglishMemory;
            if static_prefix {
                if english_static >= policy.max_english_static {
                    buckets.insert(entry.id, PublishBucket::HiddenEnglishPrefixBudget);
                    hidden.push((entry.id, LossReason::EnglishPrefixBudget));
                    continue;
                }
                english_static += 1;
            }
            match policy.intent {
                // 中文高置信:只有英文整词(用户明确确认过的完整词形)能紧跟在
                // 首位之后;所有前缀(静态或用户记忆)一律留在尾部。
                InputIntent::Chinese if prefix && !user_prefix => {
                    buckets.insert(entry.id, PublishBucket::EnglishTail);
                    english_tail.push(entry.id);
                }
                InputIntent::Chinese => {
                    buckets.insert(entry.id, PublishBucket::EnglishAfterHead);
                    english_after_head.push(entry.id);
                }
                InputIntent::Mixed if user_prefix => {
                    buckets.insert(entry.id, PublishBucket::EnglishAfterHead);
                    english_after_head.push(entry.id);
                }
                InputIntent::Mixed if prefix => {
                    // 混合意图只允许一条高置信补全紧跟首位竞争;其余留给尾部。
                    if english_static == 1 {
                        buckets.insert(entry.id, PublishBucket::EnglishAfterHead);
                        english_after_head.push(entry.id);
                    } else {
                        buckets.insert(entry.id, PublishBucket::EnglishTail);
                        english_tail.push(entry.id);
                    }
                }
                InputIntent::Mixed => {
                    buckets.insert(entry.id, PublishBucket::Whole);
                    whole.push(entry.id);
                }
                InputIntent::English | InputIntent::Unknown => {
                    buckets.insert(entry.id, PublishBucket::EnglishLead);
                    english_lead.push((entry.score, entry.rank, entry.id));
                }
            }
            continue;
        }

        if counts_as_composition(candidate) {
            if compositions >= max_compositions {
                buckets.insert(entry.id, PublishBucket::HiddenCompositionBudget);
                hidden.push((entry.id, LossReason::CompositionBudget));
                continue;
            }
            let mut family_full = false;
            let mut matched: Option<(CandidateId, usize)> = None;
            for &(anchor, count) in &selected_family {
                let Some(anchor_candidate) = pool.get(anchor) else {
                    continue;
                };
                if family::same_family(anchor_candidate, candidate) {
                    matched = Some((anchor, count));
                    if count >= max_family {
                        family_full = true;
                    }
                    break;
                }
            }
            if family_full {
                // 家族预算只读追踪:锚点是谁、已经占了几条、上限是多少。
                if let Some((anchor, count)) = matched
                    && let Some(anchor_candidate) = pool.get(anchor)
                {
                    details.family(entry.id, anchor_candidate, count, max_family, false);
                }
                buckets.insert(entry.id, PublishBucket::HiddenFamilyBudget);
                hidden.push((entry.id, LossReason::FamilyBudget));
                continue;
            }
            // 让入的候选同样记一条判定:新家族以自己为锚点,名额从 0 起算。
            match matched {
                Some((anchor, count)) => {
                    if let Some(anchor_candidate) = pool.get(anchor) {
                        details.family(entry.id, anchor_candidate, count, max_family, true);
                    }
                }
                None => details.family(entry.id, candidate, 0, max_family, true),
            }
            compositions += 1;
            match matched {
                Some((_, count)) => {
                    if let Some(slot) = selected_family.iter_mut().find(|(anchor, _)| {
                        pool.get(*anchor)
                            .is_some_and(|anchor| family::same_family(anchor, candidate))
                    }) {
                        slot.1 = count + 1;
                    }
                }
                None => {
                    // 三字及以下同音词不进入全局家族限制(蓝图 13.5)。
                    if candidate.text.chars().count() >= 4 {
                        selected_family.push((entry.id, 1));
                    }
                }
            }
            // 带质量缺陷的组合(全是单字硬拼、补全、次级读法、用户拒绝等)
            // 仍然消耗同一份整句预算,但不占精选首段:它们排在阶梯前缀与单字
            // 之后,保住分段入口。覆盖完整且没有其它质量缺陷的纠错组合整句
            // 与普通组合整句一样参与精选竞争。
            if composition_qualified_with(
                candidate,
                options.defer_correction_qualified,
                options.allow_weaker_qualified,
            ) {
                details.claim(&mut published_texts, candidate);
                buckets.insert(entry.id, PublishBucket::Complete);
                complete.push(entry.id);
            } else if details.claim(&mut published_texts, candidate) {
                buckets.insert(entry.id, PublishBucket::Deferred);
                details.fold(entry.id, PublishRefusal::FoldedBelowStaircase);
                deferred.push(entry.id);
            } else {
                buckets.insert(entry.id, PublishBucket::HiddenDuplicateText);
                details.duplicate(entry.id, &candidate.text);
                hidden.push((entry.id, LossReason::LowerUtility));
            }
            continue;
        }

        if candidate.coverage.consumes_all() {
            // 完整候选(整词、学习整句、纠错整句、预测)按原始排名竞争;
            // 只有组合整句受 5 条硬预算限制。
            details.claim(&mut published_texts, candidate);
            buckets.insert(entry.id, PublishBucket::Complete);
            complete.push(entry.id);
            continue;
        }
        if is_locked(candidate) {
            details.claim(&mut published_texts, candidate);
            buckets.insert(entry.id, PublishBucket::Whole);
            whole.push(entry.id);
            continue;
        }
        if is_single(candidate) {
            details.claim(&mut published_texts, candidate);
            buckets.insert(entry.id, PublishBucket::SingleGroup);
            singles.push(entry.id);
            continue;
        }
        if candidate.learning.learned || candidate.personal.gain() > 0.0 {
            details.claim(&mut published_texts, candidate);
            buckets.insert(entry.id, PublishBucket::Whole);
            whole.push(entry.id);
            continue;
        }
        if is_reliable_prefix(candidate) {
            details.claim(&mut published_texts, candidate);
            buckets.insert(entry.id, PublishBucket::PrefixGroup);
            prefixes.push(Prefix {
                id: entry.id,
                units: candidate.coverage.consumed_units,
                score: entry.score,
                rank: entry.rank,
            });
            continue;
        }
        // 同一文字的更低优先级变体(不同切分)不重复占位;真正需要另一种
        // 消费长度时,可靠前缀/学习前缀仍走各自的分组保留。
        if !details.claim(&mut published_texts, candidate) {
            buckets.insert(entry.id, PublishBucket::HiddenDuplicateText);
            details.duplicate(entry.id, &candidate.text);
            hidden.push((entry.id, LossReason::LowerUtility));
            continue;
        }
        buckets.insert(entry.id, PublishBucket::Other);
        other.push(entry.id);
    }

    english_lead.sort_by(|a, b| {
        b.0.total_cmp(&a.0)
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    prefixes.sort_by(|a, b| {
        b.units
            .cmp(&a.units)
            .then_with(|| b.score.total_cmp(&a.score))
            .then_with(|| a.rank.cmp(&b.rank))
            .then_with(|| a.id.cmp(&b.id))
    });
    let mut prefix_group = Vec::new();
    let mut long_prefixes = 0usize;
    let mut short_prefixes = 0usize;
    for prefix in prefixes {
        let long = prefix.units > 2;
        let used = if long {
            &mut long_prefixes
        } else {
            &mut short_prefixes
        };
        let cap = if long {
            policy.max_long_prefixes
        } else {
            policy.max_short_prefixes
        };
        if *used < cap {
            *used += 1;
            buckets.insert(prefix.id, PublishBucket::PrefixGroup);
            prefix_group.push(prefix.id);
        } else {
            buckets.insert(prefix.id, PublishBucket::Overflow);
            overflow.push(prefix.id);
        }
    }
    let mut single_group = Vec::new();
    for (index, id) in singles.iter().copied().enumerate() {
        if index < policy.max_singles {
            buckets.insert(id, PublishBucket::SingleGroup);
            single_group.push(id);
        } else {
            buckets.insert(id, PublishBucket::Overflow);
            overflow.push(id);
        }
    }

    let mut order: Vec<CandidateId> = Vec::new();
    order.extend(pinned);
    order.extend(quick_lead);
    order.extend(custom);
    order.extend(english_lead.iter().map(|&(_, _, id)| id));
    order.extend(complete);
    order.extend(whole);
    order.extend(prefix_group);
    order.extend(single_group);
    if options.deferred_before_other {
        order.extend(deferred);
        order.extend(other);
        order.extend(overflow);
    } else {
        order.extend(other);
        order.extend(overflow);
        order.extend(deferred);
    }
    order.extend(english_tail);

    // 保留可信中文首位的快捷项紧跟第一条竞争候选(旧行为:快捷项插在首位之后)。
    if !quick_after.is_empty() {
        let at = order
            .iter()
            .position(|&id| is_competitive(pool, id))
            .map(|at| at + 1)
            .unwrap_or(order.len());
        for (offset, id) in quick_after.into_iter().enumerate() {
            order.insert((at + offset).min(order.len()), id);
        }
    }
    // 中文/混合意图:英文整词与用户前缀紧跟在首位之后,静态补全留在尾部。
    if !english_after_head.is_empty()
        && matches!(policy.intent, InputIntent::Chinese | InputIntent::Mixed)
    {
        let at = order
            .iter()
            .position(|&id| !is_english_of(pool, id))
            .map(|at| at + 1)
            .unwrap_or(0);
        for (offset, id) in english_after_head.into_iter().enumerate() {
            order.insert((at + offset).min(order.len()), id);
        }
    }
    // 动作入口沿用现有已测试的优先级:排在首位之后,不抢空格上屏的文字。
    if !actions.is_empty() {
        let at = 1.min(order.len());
        for (offset, id) in actions.into_iter().enumerate() {
            order.insert((at + offset).min(order.len()), id);
        }
    }

    // 装饰(表情)跟随基座,并越过任何比基座消费更短的分段入口,避免挡住
    // 「你」这类可单独上屏的前缀。
    let mut insertions: BTreeMap<usize, Vec<CandidateId>> = BTreeMap::new();
    for (base, decos) in decorations {
        let Some(position) = order.iter().position(|&id| id == base) else {
            for id in decos {
                if !decoration_ids.contains(&id) {
                    continue;
                }
                buckets.insert(id, PublishBucket::HiddenDecorationBase);
                hidden.push((id, LossReason::LowerUtility));
            }
            continue;
        };
        let cut = pool.get(base).map_or(0, |base| base.coverage.raw_end);
        let barrier = order
            .iter()
            .enumerate()
            .filter(|&(_, id)| {
                *id != base
                    && pool.get(*id).is_some_and(|candidate| {
                        // 只有真正的分段入口(可靠前缀、首轮单字)才把装饰推后;
                        // 低优先级的同文变体不挡表情。
                        candidate.coverage.raw_end < cut
                            && (is_reliable_prefix(candidate) || is_single(candidate))
                    })
            })
            .map(|(index, _)| index)
            .max();
        let target = barrier.map_or(position, |barrier| barrier.max(position)) + 1;
        for id in decos {
            if !decoration_ids.contains(&id) {
                continue;
            }
            buckets.insert(id, PublishBucket::Decoration);
            insertions.entry(target).or_default().push(id);
        }
    }
    if !insertions.is_empty() {
        let mut rebuilt =
            Vec::with_capacity(order.len() + insertions.values().map(Vec::len).sum::<usize>());
        for (index, id) in order.into_iter().enumerate() {
            rebuilt.push(id);
            if let Some(decos) = insertions.get(&(index + 1)) {
                rebuilt.extend(decos.iter().copied());
            }
        }
        if let Some(decos) = insertions.get(&(rebuilt.len())) {
            rebuilt.extend(decos.iter().copied());
        }
        order = rebuilt;
    }

    // 首页英文静态补全预算。中文高置信时一条也不进首页;混合意图最多一条;
    // 英文高置信最多三条。超出的条目移到名单末尾,仍可翻页选中。
    let cap = policy.english_first_page();
    let mut overflow_english = Vec::new();
    let mut kept = 0usize;
    for &id in order.iter().take(page_size) {
        // 固定区域(置顶/快捷/短语/动作)优先于语言仲裁,不受英文首屏预算影响。
        if pool
            .get(id)
            .is_some_and(|candidate| candidate.placement == Placement::Competitive)
            && is_static_english(pool, id)
        {
            if kept < cap {
                kept += 1;
            } else {
                overflow_english.push(id);
            }
        }
    }
    if !overflow_english.is_empty() {
        let removed: BTreeSet<CandidateId> = overflow_english.iter().copied().collect();
        let mut rebuilt = Vec::with_capacity(order.len());
        for id in order {
            if !removed.contains(&id) {
                rebuilt.push(id);
            }
        }
        if rebuilt.len() <= page_size {
            // 名单装不满一页时,移到末尾仍在首页;此时只能收起,首屏预算才成立。
            for id in overflow_english {
                buckets.insert(id, PublishBucket::HiddenEnglishPrefixBudget);
                hidden.push((id, LossReason::EnglishPrefixBudget));
            }
        } else {
            // 移到名单末尾后它已经属于尾段分组,桶也随最终位置更新。
            for id in &overflow_english {
                buckets.insert(*id, PublishBucket::EnglishTail);
            }
            rebuilt.extend(overflow_english);
        }
        order = rebuilt;
    }

    // 近期选择:有限的首页保留偏好。只提高曝光位置,不改读音、消费范围与学习语义。
    if let Some(position) = order.iter().position(|&id| is_recent_pick(pool, id)) {
        let visible = page_size.min(5).min(order.len());
        if position >= visible && visible > 1 {
            let target = (1..visible)
                .rev()
                .find(|&index| movable(pool, order[index]));
            if let Some(target) = target {
                let id = order.remove(position);
                order.insert(target, id);
            }
        }
    }

    if order.len() > max_published {
        for id in order.drain(max_published..) {
            buckets.insert(id, PublishBucket::HiddenMaxPublishedTruncated);
            hidden.push((id, LossReason::LowerUtility));
        }
    }

    let placements: Vec<PlacementReason> = order
        .iter()
        .map(|&id| {
            if decoration_ids.contains(&id) {
                PlacementReason::Decoration
            } else {
                reason_of(pool, id)
            }
        })
        .collect();
    let (hidden, hidden_reasons): (Vec<CandidateId>, Vec<crate::trace::LossReason>) =
        hidden.into_iter().unzip();
    // 追踪只读:记录在发布结果定稿之后一次落盘,不影响上面的任何决定。
    if let Some(trace) = trace.as_deref_mut() {
        details.write_into(
            trace,
            policy.intent,
            pool,
            &order,
            &placements,
            &hidden,
            &hidden_reasons,
            &buckets,
        );
    }
    PublishOutcome {
        publication: Publication {
            ids: order,
            placements,
            hidden,
            hidden_reasons,
        },
        buckets,
    }
}

struct Entry<'a> {
    id: CandidateId,
    candidate: &'a Candidate,
    score: f64,
    rank: usize,
}

struct Prefix {
    id: CandidateId,
    units: usize,
    score: f64,
    rank: usize,
}

/// 装饰候选的基座。按召回顺序取最近的非装饰候选;基座被隐藏时装饰一并隐藏。
fn collect_decorations(
    entries: &[Entry<'_>],
) -> (
    BTreeMap<CandidateId, Vec<CandidateId>>,
    BTreeSet<CandidateId>,
) {
    let mut decorations: BTreeMap<CandidateId, Vec<CandidateId>> = BTreeMap::new();
    let mut ids = BTreeSet::new();
    let mut last_base = None;
    for entry in entries {
        if entry.candidate.source == Source::Emoji {
            // 表情模块把它们排在候选表末尾,不能按相邻位置找基座;按复制下来的
            // 切分身份(音节区间 + 消费范围)找最近的同切分非装饰候选。
            let base = entries
                .iter()
                .rev()
                .filter(|other| other.id != entry.id)
                .find(|other| {
                    other.candidate.source != Source::Emoji
                        && other.candidate.split.syllables == entry.candidate.split.syllables
                        && other.candidate.coverage.raw_end == entry.candidate.coverage.raw_end
                        && other.candidate.coverage.consumed_units
                            == entry.candidate.coverage.consumed_units
                })
                .map(|other| other.id)
                .or(last_base);
            if let Some(base) = base {
                decorations.entry(base).or_default().push(entry.id);
                ids.insert(entry.id);
            }
        } else {
            last_base = Some(entry.id);
        }
    }
    (decorations, ids)
}

fn is_english(candidate: &Candidate) -> bool {
    candidate.source.is_english() || candidate.language == Language::English
}

fn is_static_english_prefix(candidate: &Candidate) -> bool {
    candidate.source == Source::EnglishDictionary
        && candidate.reading.kind == ReadingKind::EnglishPrefix
}

fn is_static_english(pool: &CandidatePool, id: CandidateId) -> bool {
    pool.get(id).is_some_and(is_static_english_prefix)
}

fn is_english_of(pool: &CandidatePool, id: CandidateId) -> bool {
    pool.get(id).is_some_and(is_english)
}

/// 蓝图 13.4:组合整句预算只认覆盖与最优切分,不看个人加分、学习、词频或保护位。
pub fn counts_as_composition(candidate: &Candidate) -> bool {
    candidate.coverage.kind == Coverage::Whole && candidate.lexical.primary_form.is_composed()
}

/// 竞争性组合整句:没有读法缺陷,且不是全靠单字硬拼。
///
/// 纠错标记本身不是质量缺陷:只要覆盖完整、读法不吃亏、不是单字硬拼,
/// 纠错组合整句同样进入精选竞争,并占用同一份 `max_compositions` /
/// `max_family` 预算。补全、次级读法与用户明确拒绝仍只能留在 `Deferred`。
///
/// 质量只影响谁获得有限名额,不影响「谁消耗预算」:所有组合整句都计入
/// 整句预算,个人加分与学习都不能把弱整句送回精选位置。
fn composition_qualified(candidate: &Candidate) -> bool {
    composition_qualified_with(candidate, false, false)
}

/// [`composition_qualified`] 的可配置版本,只供离线反事实使用。
///
/// 线上调用恒为 `false/false`:放行合格纠错组合,不额外放行次级读法。
/// `defer_correction` 只为复现旧版「拦截全部纠错组合整句」的对照组。
fn composition_qualified_with(
    candidate: &Candidate,
    defer_correction: bool,
    allow_weaker: bool,
) -> bool {
    // 学习证据可以把整句送进精选首段,但不能扩大预算(13.4):条数上限仍然
    // 由 `max_compositions` 决定,学习只影响谁占用有限名额。
    if candidate.personal.has_whole_confirmation()
        || (candidate.learning.learned && candidate.personal.gain() > 0.0)
    {
        return true;
    }
    if candidate.personal.is_rejected()
        || (candidate.learning.correction && defer_correction)
        || candidate.learning.completion
        || (candidate.reading.weaker && !allow_weaker)
        || candidate.protection.needs_clause_prefix
    {
        return false;
    }
    let singles = candidate
        .split
        .words
        .iter()
        .filter(|word| word.chars().count() == 1)
        .count();
    let chars = candidate.text.chars().count();
    candidate.dictionary.lexical_backed || singles * 2 <= chars
}

fn copy_request<'a>(request: &PublishRequest<'a>) -> PublishRequest<'a> {
    PublishRequest {
        pool: request.pool,
        ranked: request.ranked,
        page_size: request.page_size,
        policy: request.policy,
    }
}

/// 首次发布位置:发布名单里第一条文本等于 `gold` 的候选。
fn first_gold_rank(publication: &Publication, pool: &CandidatePool, gold: &str) -> Option<usize> {
    publication
        .ids
        .iter()
        .position(|&id| pool.get(id).is_some_and(|candidate| candidate.text == gold))
}

fn first_published_text_is(publication: &Publication, pool: &CandidatePool, text: &str) -> bool {
    publication
        .ids
        .first()
        .and_then(|&id| pool.get(id))
        .is_some_and(|candidate| candidate.text == text)
}

/// 逐例审计:同一个候选池与同一份排序名单上跑一遍 P0 与全部反事实。
///
/// 只在离线诊断里调用;线上 [`publish`] 不依赖本函数,输出也不受它影响。
pub fn audit_publish(request: PublishRequest<'_>, gold: &str) -> GoldPublishAudit {
    let pool = request.pool;
    let best_pre_rank = request.ranked.iter().position(|ranked| {
        pool.get(ranked.id)
            .is_some_and(|candidate| candidate.text == gold)
    });
    let best_id = best_pre_rank.map(|rank| request.ranked[rank].id);
    let in_pool = pool.iter().any(|candidate| candidate.text == gold);
    let best = best_id.and_then(|id| pool.get(id));

    let mut counterfactual_ranks = [(PublishCounterfactual::P0Baseline, None); 8];
    let mut counterfactual_p0_top1_kept = [(PublishCounterfactual::P0Baseline, true); 8];
    let mut published_rank = None;
    let mut p0_top1_is_gold = false;
    let mut bucket = PublishBucket::NotInPool;
    for (index, scheme) in PublishCounterfactual::ALL.into_iter().enumerate() {
        let outcome = publish_outcome(
            copy_request(&request),
            PublishOptions::for_counterfactual(scheme),
        );
        let rank = first_gold_rank(&outcome.publication, pool, gold);
        let top1_is_gold = first_published_text_is(&outcome.publication, pool, gold);
        if index == 0 {
            published_rank = rank;
            p0_top1_is_gold = top1_is_gold;
            bucket = best_id
                .and_then(|id| outcome.buckets.get(&id).copied())
                .unwrap_or(PublishBucket::NotInPool);
        }
        counterfactual_ranks[index] = (scheme, rank);
        counterfactual_p0_top1_kept[index] = (scheme, !p0_top1_is_gold || top1_is_gold);
    }

    let (is_correction, is_completion, is_weaker, needs_clause_prefix, consumes_all) =
        best.map_or((false, false, false, false, false), |candidate| {
            (
                candidate.learning.correction,
                candidate.learning.completion,
                candidate.reading.weaker,
                candidate.protection.needs_clause_prefix,
                candidate.coverage.consumes_all(),
            )
        });
    let single_char_ratio_fail = best.is_some_and(|candidate| {
        let singles = candidate
            .split
            .words
            .iter()
            .filter(|word| word.chars().count() == 1)
            .count();
        singles * 2 > candidate.text.chars().count()
    });
    GoldPublishAudit {
        in_pool,
        best_pre_rank,
        published_rank,
        bucket,
        counts_as_composition: best.is_some_and(counts_as_composition),
        composition_qualified: best.is_some_and(composition_qualified),
        is_correction,
        is_completion,
        is_weaker,
        needs_clause_prefix,
        consumes_all,
        single_char_ratio_fail,
        counterfactual_ranks,
        counterfactual_p0_top1_kept,
    }
}

fn is_locked(candidate: &Candidate) -> bool {
    candidate.coverage.consumes_all()
        && (candidate.dictionary.attested_context
            || (candidate.learning.learned
                && !candidate.protection.suppress_promotion
                && candidate.personal.whole_level >= PROMOTE_LEVEL))
}

fn is_reliable_prefix(candidate: &Candidate) -> bool {
    !candidate.coverage.consumes_all()
        && candidate.reading.exact
        && candidate.reading.edits == 0
        && candidate.dictionary.trusted_reading
        && !candidate.personal.is_rejected()
        && !candidate.learning.correction
        && !candidate.learning.completion
}

fn is_single(candidate: &Candidate) -> bool {
    !candidate.coverage.consumes_all()
        && !is_english(candidate)
        && candidate.text.chars().count() == 1
        && candidate
            .text
            .chars()
            .all(|ch| matches!(ch, '\u{3400}'..='\u{4dbf}' | '\u{4e00}'..='\u{9fff}' | '\u{f900}'..='\u{faff}'))
}

fn is_competitive(pool: &CandidatePool, id: CandidateId) -> bool {
    pool.get(id)
        .is_some_and(|candidate| candidate.placement == Placement::Competitive)
}

fn is_recent_pick(pool: &CandidatePool, id: CandidateId) -> bool {
    pool.get(id)
        .is_some_and(|candidate| candidate.personal.recent_pick)
}

/// 近期选择可以越过的槽位:普通竞争候选,没有用户/上文/学习的硬保护。
fn movable(pool: &CandidatePool, id: CandidateId) -> bool {
    let Some(candidate) = pool.get(id) else {
        return false;
    };
    candidate.placement == Placement::Competitive
        && !candidate.personal.recent_pick
        && !candidate.dictionary.attested_context
        && !candidate.learning.correction
        && candidate.learning.policy.learns()
        && !is_english(candidate)
        && !is_locked(candidate)
}

fn reason_of(pool: &CandidatePool, id: CandidateId) -> PlacementReason {
    let Some(candidate) = pool.get(id) else {
        return PlacementReason::Other;
    };
    match candidate.placement {
        Placement::Pinned => PlacementReason::Pinned,
        Placement::QuickPriority => {
            if candidate.eligibility.can_lead {
                PlacementReason::QuickLead
            } else {
                PlacementReason::QuickAfterHead
            }
        }
        Placement::CustomPriority => PlacementReason::Custom,
        Placement::ActionSlot => PlacementReason::Action,
        Placement::Competitive => {
            if is_english(candidate) {
                PlacementReason::English
            } else if counts_as_composition(candidate) {
                PlacementReason::Composition
            } else if is_locked(candidate) {
                PlacementReason::Locked
            } else if is_single(candidate) {
                PlacementReason::SingleChar
            } else if is_reliable_prefix(candidate) {
                PlacementReason::ReliablePrefix
            } else if candidate.coverage.consumes_all() {
                PlacementReason::Whole
            } else {
                PlacementReason::Other
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{InputCoverage, LexicalForm, PoolRevision};

    fn request<'a>(
        pool: &'a CandidatePool,
        ranked: &'a [RankedCandidate],
        policy: &'a PublishPolicy,
    ) -> PublishRequest<'a> {
        PublishRequest {
            pool,
            ranked,
            page_size: 5,
            policy,
        }
    }

    fn ranked_of(pool: &CandidatePool) -> Vec<RankedCandidate> {
        pool.iter()
            .map(|candidate| RankedCandidate {
                id: candidate.id,
                score: candidate.legacy_score,
            })
            .collect()
    }

    fn composition(text: &str, key: &str) -> Candidate {
        let mut candidate = Candidate::new(text, Source::Dictionary);
        candidate.coverage = InputCoverage::whole(text.len(), text.len(), 4);
        candidate.lexical.primary_form = LexicalForm::Composed {
            word_count: 2,
            single_char_count: 0,
        };
        candidate.lexical.has_composition = true;
        candidate.dictionary.lexical_backed = true;
        candidate.learning.key = Some(key.to_owned());
        candidate.split.syllables = vec![(0, 1), (1, 2), (3, 4), (5, 6)];
        candidate
    }

    /// `publish_with_options` 的默认选项必须与线上 `publish` 逐位相同。
    #[test]
    fn default_options_match_public_publish_bit_for_bit() {
        let mut pool = CandidatePool::new(PoolRevision(1));
        let mut pinned = Candidate::new("置顶", Source::Dictionary);
        pinned.placement = Placement::Pinned;
        pool.insert(pinned);
        let mut quick = Candidate::new("快捷", Source::Dictionary);
        quick.placement = Placement::QuickPriority;
        pool.insert(quick);

        // 纠错 + 补全组合:即使放行纠错,补全标记仍让它留在 deferred,
        // 不占精选首段。
        let mut correction = composition("你好世界", "ni'hao'shi'jie");
        correction.learning.correction = true;
        correction.learning.completion = true;
        pool.insert(correction);
        // 家族:同一读音、差一个汉字的三条组合整句,第三条应被家族预算隐藏。
        for text in ["今天天气", "今天天汽", "今天天候"] {
            pool.insert(composition(text, "jin'tian'tian'qi"));
        }
        // 组合整句预算:第六条开始隐藏。
        for (index, text) in ["春天花开", "夏日蝉鸣", "秋收冬藏", "山河远阔", "风和日丽"]
            .into_iter()
            .enumerate()
        {
            pool.insert(composition(text, &format!("key{index}")));
        }

        // 英文静态补全 + 可靠前缀 + 单字 + 重复文本。
        let mut english = Candidate::new("hello", Source::EnglishDictionary);
        english.language = Language::English;
        english.reading.kind = ReadingKind::EnglishPrefix;
        pool.insert(english);
        let mut prefix = Candidate::new("你", Source::Dictionary);
        prefix.text = "你们".to_owned();
        prefix.coverage.kind = Coverage::Prefix;
        prefix.coverage.raw_end = 1;
        prefix.coverage.query_end = 1;
        prefix.coverage.consumed_units = 1;
        prefix.reading.exact = true;
        prefix.dictionary.trusted_reading = true;
        pool.insert(prefix);
        pool.insert(Candidate::new("你", Source::Dictionary));
        pool.insert(Candidate::new("你", Source::Dictionary));

        let policy = PublishPolicy {
            max_published: 6,
            ..PublishPolicy::default()
        };
        let ranked = ranked_of(&pool);
        let via_public = publish(request(&pool, &ranked, &policy));
        let via_options =
            publish_with_options(request(&pool, &ranked, &policy), PublishOptions::default());
        assert_eq!(via_options, via_public);
    }

    fn counterfactual_rank(
        audit: &GoldPublishAudit,
        scheme: PublishCounterfactual,
    ) -> Option<usize> {
        audit
            .counterfactual_ranks
            .iter()
            .find(|(candidate, _)| *candidate == scheme)
            .expect("scheme present")
            .1
    }

    fn correction_composition(text: &str, key: &str) -> Candidate {
        let mut candidate = composition(text, key);
        candidate.learning.correction = true;
        candidate
    }

    /// 单条候选进池后的精确发布桶。
    fn single_candidate_bucket(candidate: Candidate) -> PublishBucket {
        let mut pool = CandidatePool::new(PoolRevision(1));
        let id = pool.insert(candidate).id();
        let policy = PublishPolicy::default();
        let ranked = ranked_of(&pool);
        let outcome = publish_outcome(request(&pool, &ranked, &policy), PublishOptions::default());
        outcome.buckets[&id]
    }

    /// 合格纠错组合整句在线上 P0 进入 Complete,与普通整句竞争首页。
    #[test]
    fn qualified_correction_composition_competes_on_the_front_page() {
        let mut pool = CandidatePool::new(PoolRevision(1));
        let mut ordinary = Candidate::new("你好", Source::Dictionary);
        ordinary.coverage = InputCoverage::whole(6, 6, 2);
        pool.insert(ordinary);
        let gold = correction_composition("你好世界", "ni'hao'shi'jie");
        let gold_id = pool.insert(gold).id();

        let policy = PublishPolicy::default();
        let ranked = ranked_of(&pool);
        let outcome = publish_outcome(request(&pool, &ranked, &policy), PublishOptions::default());
        assert_eq!(outcome.buckets[&gold_id], PublishBucket::Complete);
        assert!(outcome.publication.ids.contains(&gold_id));
        assert_eq!(
            outcome.publication.placement(gold_id),
            Some(PlacementReason::Composition)
        );
        assert_eq!(
            publish(request(&pool, &ranked, &policy)),
            outcome.publication,
            "公开入口与默认选项逐位一致"
        );
    }

    /// 纠错之外的质量缺陷仍把组合整句压在 Deferred。
    #[test]
    fn correction_composition_with_other_quality_defects_stays_deferred() {
        assert_eq!(
            single_candidate_bucket(correction_composition("你好世界", "ni'hao'shi'jie")),
            PublishBucket::Complete,
            "前提:基准纠错组合是合格的"
        );

        let mut completion = correction_composition("你好世界", "ni'hao'shi'jie");
        completion.learning.completion = true;
        assert_eq!(single_candidate_bucket(completion), PublishBucket::Deferred);

        let mut weaker = correction_composition("你好世界", "ni'hao'shi'jie");
        weaker.reading.weaker = true;
        assert_eq!(single_candidate_bucket(weaker), PublishBucket::Deferred);

        let mut rejected = correction_composition("你好世界", "ni'hao'shi'jie");
        rejected.personal.explicit_rejection = 1.0;
        assert_eq!(single_candidate_bucket(rejected), PublishBucket::Deferred);

        let mut clause = correction_composition("你好世界", "ni'hao'shi'jie");
        clause.protection.needs_clause_prefix = true;
        assert_eq!(single_candidate_bucket(clause), PublishBucket::Deferred);

        // 没有词典整词背书且全部按单字硬拼:仍按单字比例拦下。
        let mut hard_spelling = correction_composition("你好世界", "ni'hao'shi'jie");
        hard_spelling.dictionary.lexical_backed = false;
        hard_spelling.split.words = ["你", "好", "世", "界"].map(str::to_owned).to_vec();
        assert_eq!(
            single_candidate_bucket(hard_spelling),
            PublishBucket::Deferred
        );
    }

    /// 纠错组合整句与普通组合整句共用同一份整句 / 家族硬预算。
    #[test]
    fn correction_compositions_still_obey_composition_and_family_budgets() {
        let policy = PublishPolicy::default();

        // 不同读音的纠错组合:前 5 条入选,第 6 条超出整句预算。
        let mut pool = CandidatePool::new(PoolRevision(1));
        let mut ids = Vec::new();
        for (index, text) in [
            "春天花开",
            "夏日蝉鸣",
            "秋收冬藏",
            "山河远阔",
            "风和日丽",
            "海阔天空",
        ]
        .into_iter()
        .enumerate()
        {
            let candidate = correction_composition(text, &format!("key{index}"));
            ids.push(pool.insert(candidate).id());
        }
        let ranked = ranked_of(&pool);
        let outcome = publish_outcome(request(&pool, &ranked, &policy), PublishOptions::default());
        for id in &ids[..policy.max_compositions] {
            assert_eq!(outcome.buckets[id], PublishBucket::Complete);
        }
        assert_eq!(
            outcome.buckets[&ids[policy.max_compositions]],
            PublishBucket::HiddenCompositionBudget
        );
        assert!(
            outcome
                .publication
                .hidden
                .contains(&ids[policy.max_compositions])
        );

        // 同一近似家族(同读音、差一个字)的纠错组合最多 2 条。
        let mut pool = CandidatePool::new(PoolRevision(1));
        let mut ids = Vec::new();
        for text in ["今天天气", "今天天汽", "今天天候"] {
            let candidate = correction_composition(text, "jin'tian'tian'qi");
            ids.push(pool.insert(candidate).id());
        }
        let ranked = ranked_of(&pool);
        let outcome = publish_outcome(request(&pool, &ranked, &policy), PublishOptions::default());
        assert_eq!(outcome.buckets[&ids[0]], PublishBucket::Complete);
        assert_eq!(outcome.buckets[&ids[1]], PublishBucket::Complete);
        assert_eq!(outcome.buckets[&ids[2]], PublishBucket::HiddenFamilyBudget);
    }

    /// 新版 P0 放行合格纠错组合整句;旧版拦截策略保留为 P3 对照组。
    #[test]
    fn correction_composition_is_published_at_p0_and_legacy_scheme_defers_it() {
        let mut pool = CandidatePool::new(PoolRevision(1));
        pool.insert(correction_composition("你好世界", "ni'hao'shi'jie"));
        let mut other = Candidate::new("你好", Source::Dictionary);
        other.coverage = InputCoverage::whole(6, 6, 2);
        pool.insert(other);

        let policy = PublishPolicy::default();
        let ranked = ranked_of(&pool);
        let audit = audit_publish(request(&pool, &ranked, &policy), "你好世界");
        assert!(audit.in_pool);
        assert_eq!(audit.best_pre_rank, Some(0));
        assert_eq!(
            audit.bucket,
            PublishBucket::Complete,
            "线上 P0 放行合格纠错组合"
        );
        assert_eq!(audit.published_rank, Some(0));
        assert!(audit.counts_as_composition);
        assert!(audit.composition_qualified);
        assert!(audit.is_correction);
        assert_eq!(
            counterfactual_rank(&audit, PublishCounterfactual::P0Baseline),
            Some(0)
        );
        assert_eq!(
            counterfactual_rank(&audit, PublishCounterfactual::P3LegacyDeferCorrection),
            Some(1),
            "对照组复现旧版拦截:纠错组合被降到 deferred"
        );
        assert_eq!(
            counterfactual_rank(&audit, PublishCounterfactual::P3bAllowWeakerQualified),
            Some(0)
        );
        assert_eq!(
            counterfactual_rank(&audit, PublishCounterfactual::P3cRelaxCompositionBudgets),
            Some(0)
        );
        // 对照组把首位让给非 gold 的整句,精确量化旧版拦截的副伤。
        for (scheme, kept) in audit.counterfactual_p0_top1_kept {
            assert_eq!(
                kept,
                scheme != PublishCounterfactual::P3LegacyDeferCorrection,
                "{scheme:?} 的 P0 首选保留状态"
            );
        }
    }

    /// 覆盖全部拒因类别的混合池:家族预算、整句预算、同文去重、英文静态预算、
    /// 装饰基座缺失与折叠各至少一条。
    fn trace_pool() -> CandidatePool {
        let mut pool = CandidatePool::new(PoolRevision(1));
        // 近似家族:前两条让入,第三条超出家族预算。
        for text in ["今天天气", "今天天汽", "今天天候"] {
            pool.insert(composition(text, "jin'tian'tian'qi"));
        }
        // 两条普通组合整句,占满前四个整句名额。
        pool.insert(composition("春天花开", "chun'tian'hua'kai"));
        pool.insert(composition("夏日蝉鸣", "xia'ri'chan'ming"));
        // 带补全缺陷的整句:消耗整句预算,但折叠到阶梯尾段。
        let mut folded = composition("秋收冬藏", "qiu'shou'dong'cang");
        folded.learning.completion = true;
        pool.insert(folded);
        // 第六条整句超出整句预算;它同时是装饰基座,基座被隐藏则装饰一并隐藏。
        let mut base = composition("山河远阔", "shan'he'yuan'kuo");
        base.split.syllables = vec![(0, 1), (1, 2), (3, 4), (5, 6)];
        let base_coverage = base.coverage;
        pool.insert(base);
        let mut emoji = Candidate::new("🌄", Source::Emoji);
        emoji.coverage = base_coverage;
        emoji.split.syllables = vec![(0, 1), (1, 2), (3, 4), (5, 6)];
        pool.insert(emoji);
        // 同文异消费:可靠前缀占位,另一条同文字的变体必须带精确赢家身份隐藏。
        let mut prefix = Candidate::new("你好", Source::Dictionary);
        prefix.coverage = InputCoverage {
            kind: Coverage::Prefix,
            raw_end: 2,
            query_end: 3,
            consumed_units: 1,
            remaining_raw: 1,
        };
        prefix.reading.exact = true;
        prefix.dictionary.trusted_reading = true;
        pool.insert(prefix);
        let mut variant = Candidate::new("你好", Source::Dictionary);
        variant.coverage = InputCoverage {
            kind: Coverage::Prefix,
            raw_end: 4,
            query_end: 6,
            consumed_units: 2,
            remaining_raw: 0,
        };
        pool.insert(variant);
        // 英文静态补全:第二条超出静态补全预算。
        for word in ["hello", "help"] {
            let mut english = Candidate::new(word, Source::EnglishDictionary);
            english.language = Language::English;
            english.reading.kind = ReadingKind::EnglishPrefix;
            pool.insert(english);
        }
        pool
    }

    /// 追踪里的拒因类别集合(隐藏 + 折叠)。
    fn refusals_of(trace: &PublishTrace) -> BTreeSet<&'static str> {
        trace
            .records()
            .iter()
            .filter_map(|record| record.outcome.refusal())
            .map(PublishRefusal::as_str)
            .collect()
    }

    /// 每条被隐藏/折叠的候选都有明确拒因,且记录与发布结果逐条对齐。
    #[test]
    fn trace_marks_every_hidden_and_folded_candidate_with_a_refusal() {
        let pool = trace_pool();
        let ranked = ranked_of(&pool);
        let policy = PublishPolicy {
            max_english_static: 1,
            ..PublishPolicy::default()
        };
        let traced = publish_traced(request(&pool, &ranked, &policy));
        let publication = &traced.publication;
        let trace = &traced.trace;
        // 每个进入本次发布的候选恰好一条记录,身份与池内候选逐字段一致。
        assert_eq!(trace.len(), ranked.len(), "每条参与排序的候选都要有记录");
        for record in trace.records() {
            let candidate = pool.get(record.key.id).expect("记录必须指向池内候选");
            assert_eq!(record.key, CandidateKey::of(candidate));
            assert_eq!(record.key.id, candidate.id, "身份必须带池内序号");
            match record.outcome {
                PublishTraceOutcome::Published => {
                    assert_eq!(
                        record.position,
                        publication.ids.iter().position(|&id| id == record.key.id)
                    );
                    assert_eq!(record.placement, publication.placement(record.key.id));
                    assert!(record.loss.is_none());
                    assert!(!record.has_refusal());
                }
                PublishTraceOutcome::Folded(refusal) => {
                    assert!(refusal.is_fold(), "折叠记录必须用折叠拒因");
                    assert!(record.position.is_some(), "折叠候选仍在发布名单里");
                    assert!(
                        publication.ids.contains(&record.key.id),
                        "折叠候选必须出现在发布名单: {}",
                        candidate.text
                    );
                    assert!(record.loss.is_none());
                }
                PublishTraceOutcome::Hidden(refusal) => {
                    assert!(!refusal.is_fold(), "隐藏记录不能借用折叠拒因");
                    assert_eq!(record.position, None);
                    let index = publication
                        .hidden
                        .iter()
                        .position(|&id| id == record.key.id)
                        .expect("隐藏记录必须出现在隐藏名单");
                    assert_eq!(Some(publication.hidden_reasons[index]), record.loss);
                    assert_eq!(Some(refusal.loss_reason()), record.loss);
                    assert!(record.has_refusal());
                }
            }
        }
        // 隐藏名单与折叠记录都必须有明确拒因,一条不漏。
        for &id in &publication.hidden {
            let record = trace.record(id).expect("隐藏候选必须有追踪记录");
            assert!(record.has_refusal(), "隐藏候选缺少明确拒因: {id:?}");
        }
        let folded: Vec<_> = trace.folded().collect();
        assert_eq!(folded.len(), 1, "带补全缺陷的组合整句应折叠一条");
        assert_eq!(
            folded[0].outcome,
            PublishTraceOutcome::Folded(PublishRefusal::FoldedBelowStaircase)
        );
        assert!(folded[0].position.is_some());
        // 本池必须真的触发全部拒因类别(名单截断另用更小的上限)。
        let refusals = refusals_of(trace);
        for expected in [
            "family_budget",
            "composition_budget",
            "duplicate_text",
            "english_static_budget",
            "decoration_base_missing",
            "folded_below_staircase",
        ] {
            assert!(
                refusals.contains(expected),
                "缺少拒因 {expected}: {refusals:?}"
            );
        }
        assert!(!refusals.contains("max_published_truncated"));
        // 名单截断:更小的上限必须给出对应的明确拒因。
        let tight = PublishPolicy {
            max_english_static: 1,
            max_published: 3,
            ..PublishPolicy::default()
        };
        let truncated = publish_traced(request(&pool, &ranked, &tight));
        assert!(
            refusals_of(&truncated.trace).contains("max_published_truncated"),
            "名单截断必须留下拒因: {:?}",
            refusals_of(&truncated.trace)
        );
        for record in truncated.trace.records() {
            if record.outcome == PublishTraceOutcome::Hidden(PublishRefusal::MaxPublishedTruncated)
            {
                assert_eq!(
                    record.loss,
                    Some(crate::trace::LossReason::LowerUtility),
                    "截断沿用既有丢因,不改隐藏名单语义"
                );
            }
        }
    }

    /// 开启/关闭追踪的输出全序一致:名单、位置理由、隐藏名单与隐藏理由逐位相同。
    #[test]
    fn traced_publish_matches_untraced_bit_for_bit() {
        let pool = trace_pool();
        let ranked = ranked_of(&pool);
        for policy in [
            PublishPolicy::default(),
            PublishPolicy {
                max_english_static: 1,
                ..PublishPolicy::default()
            },
            PublishPolicy {
                max_english_static: 1,
                max_published: 3,
                max_compositions: 1,
                ..PublishPolicy::default()
            },
            PublishPolicy::default().with_intent(InputIntent::Chinese),
            PublishPolicy::default().with_intent(InputIntent::English),
        ] {
            let plain = publish(request(&pool, &ranked, &policy));
            let traced = publish_traced(request(&pool, &ranked, &policy));
            assert_eq!(traced.publication.ids, plain.ids, "发布全序必须逐位一致");
            assert_eq!(traced.publication.placements, plain.placements);
            assert_eq!(traced.publication.hidden, plain.hidden);
            assert_eq!(traced.publication.hidden_reasons, plain.hidden_reasons);
            assert_eq!(traced.publication, plain);
            assert_eq!(traced.trace.intent, policy.intent);
        }
    }

    /// 关闭追踪时不构建任何追踪结构:发布与反事实审计都不进入记录分支。
    #[test]
    fn publishing_without_trace_builds_no_trace_state() {
        let pool = trace_pool();
        let ranked = ranked_of(&pool);
        let policy = PublishPolicy::default();
        let before = trace_builds();
        let _ = publish(request(&pool, &ranked, &policy));
        let _ = audit_publish(request(&pool, &ranked, &policy), "今天天气");
        assert_eq!(trace_builds(), before, "关闭追踪时不得构建任何追踪结构");
        let _ = publish_traced(request(&pool, &ranked, &policy));
        assert_eq!(trace_builds(), before + 1, "开启追踪时恰好构建一份追踪结构");
    }

    /// 同文异消费不被错误合并:两条记录各自带精确身份,去重指向赢家身份。
    #[test]
    fn trace_keeps_same_text_with_different_consumption_apart() {
        let mut pool = CandidatePool::new(PoolRevision(1));
        let mut keeper = Candidate::new("你好", Source::Dictionary);
        keeper.coverage = InputCoverage {
            kind: Coverage::Prefix,
            raw_end: 2,
            query_end: 3,
            consumed_units: 1,
            remaining_raw: 1,
        };
        keeper.reading.exact = true;
        keeper.dictionary.trusted_reading = true;
        let keeper_id = pool.insert(keeper).id();
        let mut variant = Candidate::new("你好", Source::Dictionary);
        variant.coverage = InputCoverage {
            kind: Coverage::Prefix,
            raw_end: 4,
            query_end: 6,
            consumed_units: 2,
            remaining_raw: 0,
        };
        let variant_id = pool.insert(variant).id();
        let policy = PublishPolicy::default();
        let ranked = ranked_of(&pool);
        let traced = publish_traced(request(&pool, &ranked, &policy));
        let key_of = |id: CandidateId| CandidateKey::of(pool.get(id).expect("池内候选"));
        assert_ne!(key_of(keeper_id), key_of(variant_id));
        assert!(!key_of(keeper_id).same_shape(&key_of(variant_id)));
        assert_eq!(
            traced.trace.records_of_text("你好").count(),
            2,
            "同文异消费必须是两条记录,不能合并"
        );
        let winner = traced.trace.record(keeper_id).expect("赢家记录");
        let loser = traced.trace.record(variant_id).expect("变体记录");
        assert_eq!(winner.outcome, PublishTraceOutcome::Published);
        assert_eq!(
            loser.outcome,
            PublishTraceOutcome::Hidden(PublishRefusal::DuplicateText)
        );
        assert_eq!(
            loser.keeper.as_ref(),
            Some(&winner.key),
            "同文去重必须指向精确赢家身份,并按跨度区分"
        );
        assert_eq!(loser.keeper.as_ref().map(|key| key.id), Some(keeper_id));
    }

    /// 家族预算只读追踪:锚点身份、已用名额与上限都能直接消费。
    #[test]
    fn trace_records_family_budget_anchor_and_capacity() {
        let mut pool = CandidatePool::new(PoolRevision(1));
        let mut ids = Vec::new();
        for text in ["今天天气", "今天天汽", "今天天候"] {
            ids.push(pool.insert(composition(text, "jin'tian'tian'qi")).id());
        }
        let policy = PublishPolicy::default();
        let ranked = ranked_of(&pool);
        let traced = publish_traced(request(&pool, &ranked, &policy));
        let checks: Vec<_> = traced.trace.family_checks().collect();
        assert_eq!(checks.len(), ids.len(), "每条同族候选都要有家族判定");
        let (anchor_record, anchor_check) = checks[0];
        assert_eq!(anchor_record.key.id, ids[0]);
        assert_eq!(anchor_check.anchor.id, ids[0]);
        assert_eq!(anchor_check.selected, 0, "新家族从 0 起算");
        assert_eq!(anchor_check.cap, policy.max_family);
        assert!(anchor_check.admitted);
        let rejected = traced.trace.record(ids[2]).expect("第三条记录");
        assert_eq!(
            rejected.outcome,
            PublishTraceOutcome::Hidden(PublishRefusal::FamilyBudget)
        );
        let check = rejected.family.as_ref().expect("家族拒因必须带锚点");
        assert_eq!(check.anchor.id, ids[0], "锚点是家族第一条入选候选");
        assert_eq!(check.selected, policy.max_family);
        assert_eq!(check.cap, policy.max_family);
        assert!(check.is_full());
        assert!(!check.admitted);
    }
    /// gold 不在池里时归因 NotInPool,不伪造位置。
    #[test]
    fn missing_gold_is_not_in_pool() {
        let mut pool = CandidatePool::new(PoolRevision(1));
        pool.insert(Candidate::new("你好", Source::Dictionary));
        let policy = PublishPolicy::default();
        let ranked = ranked_of(&pool);
        let audit = audit_publish(request(&pool, &ranked, &policy), "不存在");
        assert!(!audit.in_pool);
        assert_eq!(audit.best_pre_rank, None);
        assert_eq!(audit.published_rank, None);
        assert_eq!(audit.bucket, PublishBucket::NotInPool);
    }
}
