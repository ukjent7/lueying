//! 候选身份、输入覆盖、读法、语言学身份与候选池。
//!
//! 一个候选的每个事实只有一个归属:
//!
//! | 事实 | 归属 |
//! |---|---|
//! | 身份、来源、展示文本 | 本模块 `Candidate` 顶层字段 |
//! | 池序(加入顺序) | [`PoolOrder`] |
//! | 精确身份快照(含消费跨度) | [`CandidateIdentity`] |
//! | 吃掉多少输入、是否整串 | [`InputCoverage`] |
//! | 怎么读出来的 | [`Reading`] |
//! | 切词与逐音节区间 | [`Split`] |
//! | 整词/组合路径身份 | [`LexicalEvidence`] |
//! | 词典事实 | [`DictionaryEvidence`] |
//! | 用户事实 | [`PersonalEvidence`] |
//! | 发布槽与保护 | [`crate::Placement`]、[`crate::Protection`] |
//! | 模型资格 | [`Eligibility`] |
//! | 学习行为 | [`crate::Learning`] |
//!
//! 本模块不提供 `Candidate.full` 式的合并字段:覆盖、读法与词法身份各自独立,
//! 新增语义必须落到对应结构上。

use crate::evidence::{DictionaryEvidence, LanguageEvidence, PersonalEvidence};
use crate::policy::{Learning, Placement, Protection};

/// 候选在当前候选池里的稳定序号。
///
/// 只在取号时所属的 [`PoolRevision`] 内有效;跨版本必须重新取号。排序、分层和
/// 模型评分前后 ID 不变。禁止把候选数组下标当作跨版本身份。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct CandidateId(pub u32);

impl CandidateId {
    /// 尚未进入候选池的占位 ID。池插入时一定被改写。
    pub const UNASSIGNED: Self = Self(u32::MAX);

    /// 作为切片下标使用。
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// 候选池版本。每次候选集合变化必须换一个版本。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct PoolRevision(pub u64);

/// 候选在所属池版本里的加入顺序(池序)。
///
/// 与 [`CandidateId`] 同源:取号即定序。单独命名是因为只读账目要按池序排序
/// 与核对,而 `CandidateId` 回答的是「是哪一条」。池版本之外没有意义;尚未
/// 入池的候选([`CandidateId::UNASSIGNED`])也没有池序,账目不会记录它们。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct PoolOrder(pub u32);

impl PoolOrder {
    /// 候选的池序。
    pub fn of(candidate: &Candidate) -> Self {
        Self(candidate.id.0)
    }

    /// 作为切片下标使用。
    pub fn index(self) -> usize {
        self.0 as usize
    }
}

/// 跨语言的最小身份分类。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Language {
    Chinese,
    English,
    Mixed,
    Neutral,
}

impl Language {
    /// 按文本自身判断语言。英文模块产出的候选仍由召回方直接写 `English`。
    pub fn of_text(text: &str) -> Self {
        let chinese = text.chars().any(is_chinese_char);
        let latin = text.chars().any(|ch| ch.is_ascii_alphabetic());
        match (chinese, latin) {
            (true, true) => Self::Mixed,
            (true, false) => Self::Chinese,
            (false, true) => Self::English,
            (false, false) => Self::Neutral,
        }
    }
}

fn is_chinese_char(ch: char) -> bool {
    matches!(ch,
        '\u{3400}'..='\u{4dbf}'
        | '\u{4e00}'..='\u{9fff}'
        | '\u{f900}'..='\u{faff}'
        | '\u{20000}'..='\u{2fa1f}'
    )
}

/// 候选从哪里被召回。来源只描述召回入口,不描述排序结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum Source {
    /// 中文词典整词或词图节点。
    Dictionary,
    /// 多个词典词拼成的组合路径。
    Composition,
    /// 用户词库里的中文词。
    UserWord,
    /// 原样输入记忆(同一击键串上屏过的词)。
    RawMemory,
    /// 近期选择。
    RecentPick,
    /// 英文静态词典。
    EnglishDictionary,
    /// 英文用户记忆。
    EnglishMemory,
    /// 真正的混合路径(中文 + 英文跨度)。
    MixedComposition,
    /// 用户自定义短语。
    CustomPhrase,
    /// 日期、时间、星期、数字、符号等快捷输入。
    Quick,
    /// 下一词联想。
    Prediction,
    /// 表情装饰。
    Emoji,
    /// 邮箱/网址。
    Address,
    /// 动作命令。
    Action,
    /// 原样上屏的字面文本。
    Literal,
    /// 形码码表。
    CodeTable,
}

impl Source {
    /// 是否来自英文召回。
    pub fn is_english(self) -> bool {
        matches!(self, Self::EnglishDictionary | Self::EnglishMemory)
    }

    /// 是否属于显式快捷展示槽。
    pub fn is_quick_slot(self) -> bool {
        matches!(self, Self::Quick | Self::CustomPhrase | Self::Address)
    }
}

/// 是否吃完当前输入,以及吃完的是不是补全或命令。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum Coverage {
    /// 覆盖整个输入。
    Whole,
    /// 覆盖输入的一个前缀,剩余输入继续组合。
    #[default]
    Prefix,
    /// 输入结束后的下一词预测;可以吃完输入,但仍然属于补全。
    Prediction,
    /// 整串命令或字面动作。
    Command,
}

/// 输入覆盖的完整证据。
///
/// 英文补全可以消费完整输入(`ba → bad`)却仍属于补全:它落在 [`Coverage::Whole`]
/// 与 [`ReadingKind::EnglishPrefix`] 的组合上,不能只看任何一个字段。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct InputCoverage {
    pub kind: Coverage,
    /// 在原始击键串上的消费终点(字节,不含两侧隔音符)。
    pub raw_end: usize,
    /// 在方案展开后的查询串上的消费终点(字节)。
    pub query_end: usize,
    /// 吃掉的音节数。
    pub consumed_units: usize,
    /// 未消费的原始输入字节数。
    pub remaining_raw: usize,
}

impl InputCoverage {
    /// 覆盖整个输入的候选。
    pub fn whole(raw_end: usize, query_end: usize, consumed_units: usize) -> Self {
        Self {
            kind: Coverage::Whole,
            raw_end,
            query_end,
            consumed_units,
            remaining_raw: 0,
        }
    }

    /// 是否吃完当前输入(预测与命令也吃完)。
    pub fn consumes_all(&self) -> bool {
        !matches!(self.kind, Coverage::Prefix)
    }

    /// 是否是前缀候选。
    pub fn is_prefix(&self) -> bool {
        matches!(self.kind, Coverage::Prefix)
    }
}

/// 读法类型。与 [`Source`] 正交:同一个词典词可以由全拼、简拼或模糊读法命中。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum ReadingKind {
    /// 逐音节完整拼音。
    FullPinyin,
    /// 全部音节的声母简拼。
    Abbreviation,
    /// 全拼与简拼混合。
    MixedPinyin,
    /// 模糊音扩写。
    Fuzzy,
    /// 手误纠正。
    Typo,
    /// 末音节补全。
    SyllableCompletion,
    /// 英文整词精确命中。
    EnglishExact,
    /// 英文前缀补全。
    EnglishPrefix,
    /// 原样字面文本(快捷、符号、表情、形码)。
    Literal,
    /// 没有读法(命令)。
    #[default]
    None,
}

/// 读法证据。信道代价与读法类型一起保存,避免把「是否可信」写进词典证据。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Reading {
    pub kind: ReadingKind,
    /// 读法精确:没有简拼、手误、模糊改动、补全。
    pub exact: bool,
    /// 模糊改动处数。
    pub edits: u16,
    /// 命中的模糊组位掩码(0 表示精确)。
    pub groups: u8,
    /// 这种读法的信道代价(nat,正值)。
    pub channel_cost: f64,
    /// 只是完整音节词的次级简拼读法;仍可手动选。
    pub weaker: bool,
}

/// 切词结果与逐音节原始区间。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Split {
    /// 候选文本的切词结果;单个前缀词就是它本身。
    pub words: Vec<String>,
    /// 各音节在原始击键串上的字节区间(回删与逐段上屏用)。
    pub syllables: Vec<(usize, usize)>,
}

/// 最优路径的语言学身份。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum LexicalForm {
    /// 独立词典整词。
    #[default]
    WholeLexeme,
    /// 多个词/单字拼成的组合。
    Composed {
        word_count: u16,
        single_char_count: u16,
    },
    /// 用户学过的短语。
    LearnedPhrase,
    /// 不是词:快捷、表情、命令、英文补全等。
    NonLexical,
}

impl LexicalForm {
    /// 是否是多词拼接的整句。
    ///
    /// 组合整句预算(蓝图 13.4)只认这个判断:用户学过的整句仍然是组合,
    /// 学习可以增加它入选的概率,但不能扩大预算。
    pub fn is_composed(self) -> bool {
        matches!(self, Self::Composed { .. } | Self::LearnedPhrase)
    }
}

/// 词法证据。整词路径与组合路径可以同时成立,最优路径的实际切分决定
/// [`LexicalEvidence::primary_form`]。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct LexicalEvidence {
    /// 存在独立词典整词路径。
    pub has_dictionary_whole: bool,
    /// 存在组合路径。
    pub has_composition: bool,
    /// 最优路径的身份。
    pub primary_form: LexicalForm,
}

/// 模型资格。只回答「这个候选能不能参与某类决定」,不回答「它应该排第几」。
///
/// Phase 1 不读取这些字段;Phase 5 由准入规划写入。默认值全部允许,避免新结构
/// 在尚未接入时悄悄收紧产品行为。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct Eligibility {
    /// 可以交给神经模型评分。
    pub neural_score: bool,
    /// 可以竞争首位。
    pub can_lead: bool,
    /// 可以被隐藏(整句硬预算、近似分组等)。
    pub can_hide: bool,
    /// 可以写入用户词库。
    pub can_learn: bool,
    /// 可以自动上屏。
    pub can_auto_commit: bool,
}

impl Default for Eligibility {
    fn default() -> Self {
        Self {
            neural_score: true,
            can_lead: true,
            can_hide: true,
            can_learn: true,
            can_auto_commit: true,
        }
    }
}

/// 候选池中的一个候选。
#[derive(Clone, Debug, PartialEq)]
pub struct Candidate {
    /// 当前池版本内的稳定 ID。
    pub id: CandidateId,
    /// 上屏/展示文本。
    pub text: String,
    /// 语言分类。
    pub language: Language,
    /// 召回来源。
    pub source: Source,

    /// 覆盖了哪段输入。
    pub coverage: InputCoverage,
    /// 怎么读出来的。
    pub reading: Reading,
    /// 切词与逐音节区间。
    pub split: Split,
    /// 词法身份。
    pub lexical: LexicalEvidence,

    /// 词典事实。
    pub dictionary: DictionaryEvidence,
    /// 条件语言模型分项(只做归因,不再次计入 `legacy_score`)。
    pub language_evidence: LanguageEvidence,
    /// 等价路径合并条数。只做摘要,不影响排序。
    pub merged_paths: u32,
    /// 个人事实。
    pub personal: PersonalEvidence,

    /// 发布槽。
    pub placement: Placement,
    /// 用户意图保护位。
    pub protection: Protection,
    /// 模型资格。
    pub eligibility: Eligibility,
    /// 学习行为。
    pub learning: Learning,

    /// 候选窗灰字提示(补全注音、快捷分类名等)。不参与排序。
    pub hint: Option<String>,
    /// 动作候选要执行的命令 id;普通候选为空。
    pub action: Option<String>,
    /// 当前结果集的原始首选锚点(旧 `evidence_anchor`)。
    pub evidence_anchor: bool,

    /// 旧实现 `Candidate.full` 的兼容位。
    ///
    /// 旧字段把「整串读法」和「展示位置」混在一起:英文补全消费完整输入却仍
    /// 标 `false`,近期选择只吃掉部分输入却标 `true`。Phase 1 只用它把候选无损
    /// 还原给旧发布器;新逻辑一律读 [`Self::coverage`]。Phase 7 删除。
    pub legacy_full: bool,
    /// 旧排序总分。Phase 1 保留它做行为回放对照;新评分写入独立字段(Phase 2)。
    pub legacy_score: f64,
}

impl Candidate {
    /// 新候选的最小构造。ID 由 [`CandidatePool::insert`] 分配。
    pub fn new(text: impl Into<String>, source: Source) -> Self {
        let text = text.into();
        Self {
            id: CandidateId::UNASSIGNED,
            language: Language::of_text(&text),
            text,
            source,
            coverage: InputCoverage::default(),
            reading: Reading::default(),
            split: Split::default(),
            lexical: LexicalEvidence::default(),
            dictionary: DictionaryEvidence::default(),
            language_evidence: LanguageEvidence::default(),
            merged_paths: 0,
            personal: PersonalEvidence::default(),
            placement: Placement::default(),
            protection: Protection::default(),
            eligibility: Eligibility::default(),
            learning: Learning::default(),
            hint: None,
            action: None,
            evidence_anchor: false,
            legacy_full: false,
            legacy_score: 0.0,
        }
    }

    /// 是否属于用户显式保护的位置。
    pub fn is_protected(&self) -> bool {
        self.placement.is_protected()
    }

    /// 是否禁止学习。只影响学习,不影响展示、排序或模型资格。
    pub fn suppresses_learning(&self) -> bool {
        self.learning.suppresses_learning()
    }

    /// 是否吃完当前输入。
    pub fn consumes_all(&self) -> bool {
        self.coverage.consumes_all()
    }
}

/// 一条候选的精确身份快照:文本、来源、语言、读法与消费跨度。
///
/// 身份按**召回事实**区分,不按文本合并:同一文本吃满输入与只吃前缀是两个
/// 不同候选,`coverage` 不同即身份不同。逐音节区间仍归 [`Split`],不复制到
/// 身份里——每个事实只有一个归属。
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct CandidateIdentity {
    /// 池内身份。
    pub id: CandidateId,
    /// 池序(加入顺序)。
    pub pool_order: PoolOrder,
    /// 展示文本。
    pub text: String,
    /// 召回来源。
    pub source: Source,
    /// 语言分类。
    pub language: Language,
    /// 消费跨度:吃完哪些输入、还剩多少。
    pub coverage: InputCoverage,
    /// 读法类型;读法细节(代价、模糊组)仍在 [`Reading`] 里。
    pub reading: ReadingKind,
    /// 读法改动处数(模糊/手误)。
    pub reading_edits: u16,
}

impl CandidateIdentity {
    /// 从池内候选取只读身份快照。
    pub fn of(candidate: &Candidate) -> Self {
        Self {
            id: candidate.id,
            pool_order: PoolOrder::of(candidate),
            text: candidate.text.clone(),
            source: candidate.source,
            language: candidate.language,
            coverage: candidate.coverage,
            reading: candidate.reading.kind,
            reading_edits: candidate.reading.edits,
        }
    }

    /// 消费跨度:`(raw_end, query_end, consumed_units, remaining_raw)`。
    pub fn consumption_span(&self) -> (usize, usize, usize, usize) {
        (
            self.coverage.raw_end,
            self.coverage.query_end,
            self.coverage.consumed_units,
            self.coverage.remaining_raw,
        )
    }

    /// 是否与另一身份是同一次召回(文本、来源、语言、读法、消费跨度全同)。
    ///
    /// 池内同一 ID 只出现一次,这个方法回答的是「跨池/跨帧的两条记录是不是
    /// 同一个候选」;文本相同但消费跨度不同一律返回 `false`。
    pub fn same_occurrence(&self, other: &Self) -> bool {
        self.text == other.text
            && self.source == other.source
            && self.language == other.language
            && self.coverage == other.coverage
            && self.reading == other.reading
            && self.reading_edits == other.reading_edits
    }
}

/// 一个候选在当前池版本内的引用。跨版本解析必须失败。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub struct CandidateRef {
    revision: PoolRevision,
    id: CandidateId,
}

impl CandidateRef {
    /// 取号时的池版本。
    pub fn revision(self) -> PoolRevision {
        self.revision
    }

    /// 池内序号。
    pub fn id(self) -> CandidateId {
        self.id
    }
}

/// 一次输入版本的候选实体集合。
///
/// 池只做去重后的身份管理,不排序;发布顺序是发布器的事(Phase 2)。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct CandidatePool {
    revision: PoolRevision,
    candidates: Vec<Candidate>,
}

impl CandidatePool {
    /// 空池。
    pub fn new(revision: PoolRevision) -> Self {
        Self {
            revision,
            candidates: Vec::new(),
        }
    }

    /// 用已有候选建池,按迭代顺序分配 ID。
    pub fn with_candidates(
        revision: PoolRevision,
        candidates: impl IntoIterator<Item = Candidate>,
    ) -> Self {
        let mut pool = Self::new(revision);
        for candidate in candidates {
            pool.insert(candidate);
        }
        pool
    }

    /// 当前版本。
    pub fn revision(&self) -> PoolRevision {
        self.revision
    }

    /// 加入一个候选并分配 ID。返回的引用只在当前版本有效。
    pub fn insert(&mut self, mut candidate: Candidate) -> CandidateRef {
        let index = u32::try_from(self.candidates.len()).expect("candidate pool fits u32 ids");
        candidate.id = CandidateId(index);
        self.candidates.push(candidate);
        CandidateRef {
            revision: self.revision,
            id: CandidateId(index),
        }
    }

    /// 池内全部候选,保持加入顺序。
    pub fn candidates(&self) -> &[Candidate] {
        &self.candidates
    }

    /// 迭代池内候选。
    pub fn iter(&self) -> std::slice::Iter<'_, Candidate> {
        self.candidates.iter()
    }

    /// 按 ID 取候选。无需校验版本:ID 只在当前池里解释。
    pub fn get(&self, id: CandidateId) -> Option<&Candidate> {
        self.candidates.get(id.index())
    }

    /// 按 [`CandidateRef`] 取候选;版本不符返回 `None`。
    pub fn resolve(&self, reference: CandidateRef) -> Option<&Candidate> {
        (reference.revision == self.revision)
            .then(|| self.get(reference.id))
            .flatten()
    }

    /// 为当前池里的 ID 生成可跨接口传递的引用。
    pub fn reference(&self, id: CandidateId) -> Option<CandidateRef> {
        self.get(id).map(|_| CandidateRef {
            revision: self.revision,
            id,
        })
    }

    /// 文本在当前池中的 ID。
    pub fn id_of(&self, text: &str) -> Option<CandidateId> {
        self.candidates
            .iter()
            .find(|candidate| candidate.text == text)
            .map(|candidate| candidate.id)
    }

    /// 全部候选文本,按池内顺序。
    pub fn texts(&self) -> impl Iterator<Item = &str> {
        self.candidates
            .iter()
            .map(|candidate| candidate.text.as_str())
    }

    pub fn len(&self) -> usize {
        self.candidates.len()
    }

    pub fn is_empty(&self) -> bool {
        self.candidates.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_candidates_start_with_empty_language_evidence() {
        let candidate = Candidate::new("你好", Source::Dictionary);
        assert_eq!(candidate.language_evidence, LanguageEvidence::default());
        assert_eq!(candidate.merged_paths, 0);
    }

    /// 同一文本、不同消费跨度是两个身份;池序与 `CandidateId` 同源。
    #[test]
    fn identity_keeps_same_text_with_different_spans_apart() {
        let mut whole = Candidate::new("好", Source::Dictionary);
        whole.coverage = InputCoverage::whole(6, 6, 2);
        let mut prefix = Candidate::new("好", Source::Dictionary);
        prefix.coverage = InputCoverage {
            kind: Coverage::Prefix,
            raw_end: 3,
            query_end: 3,
            consumed_units: 1,
            remaining_raw: 3,
        };
        let mut pool = CandidatePool::new(crate::PoolRevision(3));
        let whole_id = pool.insert(whole).id();
        let prefix_id = pool.insert(prefix).id();

        let whole_identity = CandidateIdentity::of(pool.get(whole_id).unwrap());
        let prefix_identity = CandidateIdentity::of(pool.get(prefix_id).unwrap());
        assert_eq!(whole_identity.text, prefix_identity.text);
        assert_ne!(whole_identity, prefix_identity, "同文异消费不是同一身份");
        assert_ne!(
            whole_identity.consumption_span(),
            prefix_identity.consumption_span()
        );
        assert!(!whole_identity.same_occurrence(&prefix_identity));
        assert!(
            whole_identity.same_occurrence(&CandidateIdentity::of(pool.get(whole_id).unwrap()))
        );
        assert_eq!(
            whole_identity.pool_order,
            PoolOrder::of(pool.get(whole_id).unwrap())
        );
        assert_eq!(whole_identity.pool_order.index(), whole_id.index());
        assert_eq!(prefix_identity.pool_order.index(), prefix_id.index());
    }
}
