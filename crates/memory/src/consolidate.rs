//! 有界 Inbox、敏感内容过滤与确定性增量整理器(规格 4.9 / 4.10 / 4.11)。
//!
//! 整理器只做确定性算法,不读时钟、不做 I/O、不依赖任何外部 crate:
//!
//! * [`Inbox`] 分为普通稳定事件队列与高优先级控制通路。普通队列达到
//!   [`MAX_STABLE_QUEUE`] 时只丢弃溢出的低优先级事件并累计过载计数;
//!   控制通路(撤回/删除/清空)另有独立容量,永不因普通队列满而丢弃。
//! * [`classify_sensitive`] 在事件进入可持久化队列**之前**执行,拦截密码、
//!   验证码、长数字串、邮箱、电话/证件/银行卡号、URL、令牌、访问密钥、
//!   文件路径、高熵字符串与超长标识符。过滤只是附加防线,不替代权限。
//! * [`Consolidator`] 按 [`CommitId`] 幂等去重并保存撤回墓碑;晋升门槛见
//!   [`FactEvidence::is_promoted`]。T12 明确**不启用自动跨域晋升**:
//!   `Global` 与各 `Domain(ScopeId)` 严格隔离,分域事实绝不复制到全局。
//! * 每次状态变化生成新的不可变 [`IndexSnapshot`] 与单调 [`MemoryRevision`]。
//!   整理按事件预算步进,可随时中断;高优先级控制通路先于普通事件执行。
//!
//! 这里的容量与门槛沿用规格 4.9 / 4.10 的首版实验值,不是已验证的产品参数;
//! 证据权重拆分留给 T13,自动跨域晋升与阴影评测留给 T14/T17。

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;

use crate::event::{CommitId, MemoryRevision, MemoryScope, ScopeId};
use crate::index::{
    MemoryIndex, MemoryIndexBuilder, RawMemory, TransitionMemory, WholeConfirmation, WordMemory,
};

/// 普通稳定事件队列的硬上限(规格 4.9 首版值)。
pub const MAX_STABLE_QUEUE: usize = 4096;

/// 高优先级控制通路的独立容量。满了以后**立即就地执行**,绝不丢弃。
pub const MAX_CONTROL_QUEUE: usize = 1024;

/// 单个稳定事件携带的事实上限。
pub const MAX_FACTS_PER_EVENT: usize = 8;

/// 防重放表保留的提交身份上限。超过后最老的身份被淘汰,与规格 4.11
/// 「严格逐事件撤回受贡献历史保留期限约束」一致。
pub const MAX_REPLAY_IDS: usize = 16_384;

/// 单个事实最多保留的会话数(只用于判断跨会话独立证据)。
pub const MAX_SESSIONS_PER_FACT: usize = 64;

/// 新词序关系至少需要的可证明连续写回次数(规格 4.10)。
pub const MIN_TRANSITION_CONFIRMATIONS: u32 = 2;

/// 新自动组合至少需要的独立确认次数(规格 4.10)。
pub const MIN_CONSTRUCTED_CONFIRMATIONS: u32 = 3;

/// 新自动组合至少需要覆盖的会话数(规格 4.10)。
pub const MIN_CONSTRUCTED_SESSIONS: usize = 2;

/// 原串绑定至少需要的重复确认次数。规格只要求与整句确认分开统计;
/// 首版取与词序相同的 2 次,避免一次击键就固化成长期个人记忆。
pub const MIN_RAW_CONFIRMATIONS: u32 = 2;

/// 单次空闲整理的默认事件预算;CPU 时间片由调用方按 2～5ms 目标折算。
pub const STEP_EVENT_BUDGET: usize = 64;

/// 任何单个字符串进入队列前的硬长度上限(字符数)。
pub const MAX_TEXT_CHARS: usize = 64;

/// 单个自动组合在快照里保留的条数上限(确定性截断)。
pub const MAX_CONSTRUCTED_PER_SCOPE: usize = 32;

/// 视为「长数字串」的最短连续数字数。6 位覆盖最短验证码,同时覆盖
/// 11 位手机号、16～19 位银行卡号与 18 位证件号(规格 4.10 列举项)。
pub const MIN_DIGIT_RUN: usize = 6;

/// 不含分隔符的 ASCII 混合串达到该长度即按高熵/超长标识符拦截。
pub const MAX_ASCII_RUN: usize = 32;

// ---------------------------------------------------------------------------
// 敏感内容过滤
// ---------------------------------------------------------------------------

/// 高风险内容的粗分类。只用于统计与否决,不携带任何原文。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum SensitiveKind {
    /// 密码、验证码、令牌、访问密钥等凭据关键词。
    Credential,
    /// 长数字串:验证码、电话、证件号、银行卡号。
    DigitRun,
    /// 邮箱地址。
    Email,
    /// URL。
    Url,
    /// 文件路径。
    FilePath,
    /// 高熵字符串或超长标识符。
    HighEntropy,
    /// 超过 [`MAX_TEXT_CHARS`] 的超长文本。
    Overlong,
    /// 含控制字符,疑似编码块或二进制串。
    Control,
}

/// 判断一段文本是否属于高风险敏感内容。
///
/// 规则是模式匹配的保守近似:宁可多拦截,也不把凭据写进长期记忆。
/// 空文本不算敏感(由结构校验另行拒绝)。
pub fn classify_sensitive(text: &str) -> Option<SensitiveKind> {
    if text.is_empty() {
        return None;
    }
    if text.chars().count() > MAX_TEXT_CHARS {
        return Some(SensitiveKind::Overlong);
    }
    if text.chars().any(char::is_control) {
        return Some(SensitiveKind::Control);
    }

    // URL / 文件路径优先:两者都绝不能进入长期记忆。
    if text.contains("://")
        || text.starts_with("www.")
        || text.starts_with("http")
        || text.contains("\\\\")
    {
        return Some(SensitiveKind::Url);
    }
    if text.contains('/') || text.contains('\\') {
        return Some(SensitiveKind::FilePath);
    }
    if text.contains('@') {
        return Some(SensitiveKind::Email);
    }

    // 凭据关键词:CJK 与 ASCII 两条都不区分大小写。
    let lowered = text.to_ascii_lowercase();
    const CREDENTIAL_MARKERS: [&str; 14] = [
        "password",
        "passwd",
        "secret",
        "token",
        "bearer",
        "sk-",
        "ghp_",
        "xoxb-",
        "akia",
        "apikey",
        "api_key",
        "密码",
        "验证码",
        "口令",
    ];
    if CREDENTIAL_MARKERS
        .iter()
        .any(|marker| lowered.contains(marker) || text.contains(marker))
    {
        return Some(SensitiveKind::Credential);
    }

    if has_long_digit_run(text) {
        return Some(SensitiveKind::DigitRun);
    }
    if has_high_entropy_run(text) {
        return Some(SensitiveKind::HighEntropy);
    }
    None
}

/// [`classify_sensitive`] 的布尔快捷方式。
pub fn is_sensitive(text: &str) -> bool {
    classify_sensitive(text).is_some()
}

/// 跳过常见数字分隔符后,是否存在连续 [`MIN_DIGIT_RUN`] 位数字。
fn has_long_digit_run(text: &str) -> bool {
    let mut run = 0usize;
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            run += 1;
            if run >= MIN_DIGIT_RUN {
                return true;
            }
        } else if matches!(ch, '-' | ' ' | '(' | ')' | '+' | '.' | '_') {
            // 分隔符不打断电话/银行卡/证件号的数字串。
        } else {
            run = 0;
        }
    }
    false
}

/// 连续的 ASCII 字母数字/编码字符块是否达到高熵或超长标识符标准。
fn has_high_entropy_run(text: &str) -> bool {
    let mut run = 0usize;
    let mut upper = false;
    let mut lower = false;
    let mut digit = false;

    let flush = |run: usize, upper: bool, lower: bool, digit: bool| {
        if run >= MAX_ASCII_RUN {
            return true;
        }
        // 20 位以上、同时含大小写与数字的 ASCII 块按疑似编码处理。
        run >= 20 && upper && lower && digit
    };

    for ch in text.chars() {
        let token = ch.is_ascii_alphanumeric() || matches!(ch, '_' | '+' | '=');
        if token {
            run += 1;
            upper |= ch.is_ascii_uppercase();
            lower |= ch.is_ascii_lowercase();
            digit |= ch.is_ascii_digit();
        } else {
            if flush(run, upper, lower, digit) {
                return true;
            }
            run = 0;
            upper = false;
            lower = false;
            digit = false;
        }
    }
    flush(run, upper, lower, digit)
}

// ---------------------------------------------------------------------------
// 事件词汇
// ---------------------------------------------------------------------------

/// 长期记忆事实的类别(规格 4.10)。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum FactKind {
    /// 明确选择的整词。
    #[default]
    ExplicitWord,
    /// 明确选择的完整整句。
    ExplicitSentence,
    /// 连续分段形成的表达。
    ConstructedPhrase,
    /// 已确认的相邻词对。
    Transition,
    /// 原始击键匹配。
    RawBinding,
    /// 明确英文选择(首版只独立统计,不进 T11 索引)。
    EnglishConfirmed,
    /// 明确混合表达(首版只独立统计,不进 T11 索引)。
    MixedConfirmed,
    /// 可衰减的纠正证据。
    Correction,
}

/// 一个稳定事件里的单条事实。
///
/// 字符串字段只包含本 IME 自己写出的片段与学习键,不包含宿主正文。
#[derive(Clone, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum MemoryFact {
    /// 明确选择整词。
    Word { key: String, word: String },
    /// 明确选择完整整句。
    Sentence { key: String, text: String },
    /// 连续分段形成的自动组合。
    Constructed { text: String },
    /// 已确认的相邻词对。
    Transition { previous: String, next: String },
    /// 原始击键匹配。
    Raw { typed: String, word: String },
    /// 明确英文选择。
    English { word: String },
    /// 明确混合表达。
    Mixed { text: String },
    /// 纠正证据。
    Correction { key: String, word: String },
}

impl MemoryFact {
    /// 事实类别。
    pub const fn kind(&self) -> FactKind {
        match self {
            Self::Word { .. } => FactKind::ExplicitWord,
            Self::Sentence { .. } => FactKind::ExplicitSentence,
            Self::Constructed { .. } => FactKind::ConstructedPhrase,
            Self::Transition { .. } => FactKind::Transition,
            Self::Raw { .. } => FactKind::RawBinding,
            Self::English { .. } => FactKind::EnglishConfirmed,
            Self::Mixed { .. } => FactKind::MixedConfirmed,
            Self::Correction { .. } => FactKind::Correction,
        }
    }

    /// 结构是否完整:不允许空键、空词面或超长文本。
    pub fn is_valid(&self) -> bool {
        let text_ok = |text: &str| !text.is_empty() && text.chars().count() <= MAX_TEXT_CHARS;
        match self {
            Self::Word { key, word }
            | Self::Sentence { key, text: word }
            | Self::Correction { key, word } => text_ok(key) && text_ok(word),
            Self::Constructed { text } | Self::Mixed { text } => text_ok(text),
            Self::Transition { previous, next } => text_ok(previous) && text_ok(next),
            Self::Raw { typed, word } => text_ok(typed) && text_ok(word),
            Self::English { word } => text_ok(word),
        }
    }

    /// 是否包含高风险内容。
    pub fn is_sensitive(&self) -> bool {
        match self {
            Self::Word { key, word }
            | Self::Sentence { key, text: word }
            | Self::Correction { key, word } => is_sensitive(key) || is_sensitive(word),
            Self::Constructed { text } | Self::Mixed { text } => is_sensitive(text),
            Self::Transition { previous, next } => is_sensitive(previous) || is_sensitive(next),
            Self::Raw { typed, word } => is_sensitive(typed) || is_sensitive(word),
            Self::English { word } => is_sensitive(word),
        }
    }
}

/// 一条已稳定、等待后台整理的事件。
///
/// `commit` 是防重放与撤回的唯一身份;一次事件携带一组同源事实。
/// `continuity_proven` 表示宿主写回证明了两段连续上屏,只有它为真时
/// [`MemoryFact::Transition`] 才可能被计为词序证据。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StableEvent {
    pub commit: CommitId,
    pub session: u64,
    pub scope: MemoryScope,
    pub at: u64,
    /// 入队时由整理器写入的单调序号;按词条/作用域删除时用作水位线,
    /// 只否决删除之前入队的事件,删除之后的新学习仍然有效。
    pub seq: u64,
    /// 入队时由整理器写入的整理代次;清空记忆后旧代次事件一律拒绝。
    pub epoch: u64,
    pub continuity_proven: bool,
    pub facts: Vec<MemoryFact>,
}

impl StableEvent {
    /// 构造事件;事实按类别与字段排序去重,保证快照编码确定性。
    pub fn new(
        commit: CommitId,
        session: u64,
        scope: MemoryScope,
        at: u64,
        facts: Vec<MemoryFact>,
    ) -> Self {
        let mut facts = facts;
        facts.sort();
        facts.dedup();
        Self {
            commit,
            session,
            scope,
            at,
            seq: 0,
            epoch: 0,
            continuity_proven: false,
            facts,
        }
    }

    /// 标记宿主已经证明连续写回。
    pub fn with_continuity(mut self, proven: bool) -> Self {
        self.continuity_proven = proven;
        self
    }

    /// 结构是否完整。
    pub fn is_valid(&self) -> bool {
        self.commit.is_assigned()
            && !self.facts.is_empty()
            && self.facts.len() <= MAX_FACTS_PER_EVENT
            && self.facts.iter().all(MemoryFact::is_valid)
    }

    /// 是否包含高风险内容。
    pub fn is_sensitive(&self) -> bool {
        self.facts.iter().any(MemoryFact::is_sensitive)
    }
}

/// 可精确寻址的一条派生事实身份。作用域是身份的一部分:
/// `Global` 与任意 `Domain` 的同名词面绝不互相覆盖。
#[derive(Clone, Debug, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub enum FactKey {
    Word {
        scope: MemoryScope,
        key: String,
        word: String,
    },
    Sentence {
        scope: MemoryScope,
        key: String,
        text: String,
    },
    Constructed {
        scope: MemoryScope,
        text: String,
    },
    Transition {
        scope: MemoryScope,
        previous: String,
        next: String,
    },
    Raw {
        scope: MemoryScope,
        typed: String,
        word: String,
    },
    English {
        scope: MemoryScope,
        word: String,
    },
    Mixed {
        scope: MemoryScope,
        text: String,
    },
    Correction {
        scope: MemoryScope,
        key: String,
        word: String,
    },
}

impl FactKey {
    /// 由事件作用域与事实构造身份。
    pub fn from_fact(scope: MemoryScope, fact: &MemoryFact) -> Self {
        match fact {
            MemoryFact::Word { key, word } => Self::Word {
                scope,
                key: key.clone(),
                word: word.clone(),
            },
            MemoryFact::Sentence { key, text } => Self::Sentence {
                scope,
                key: key.clone(),
                text: text.clone(),
            },
            MemoryFact::Constructed { text } => Self::Constructed {
                scope,
                text: text.clone(),
            },
            MemoryFact::Transition { previous, next } => Self::Transition {
                scope,
                previous: previous.clone(),
                next: next.clone(),
            },
            MemoryFact::Raw { typed, word } => Self::Raw {
                scope,
                typed: typed.clone(),
                word: word.clone(),
            },
            MemoryFact::English { word } => Self::English {
                scope,
                word: word.clone(),
            },
            MemoryFact::Mixed { text } => Self::Mixed {
                scope,
                text: text.clone(),
            },
            MemoryFact::Correction { key, word } => Self::Correction {
                scope,
                key: key.clone(),
                word: word.clone(),
            },
        }
    }

    /// 事实类别。
    pub fn kind(&self) -> FactKind {
        match self {
            Self::Word { .. } => FactKind::ExplicitWord,
            Self::Sentence { .. } => FactKind::ExplicitSentence,
            Self::Constructed { .. } => FactKind::ConstructedPhrase,
            Self::Transition { .. } => FactKind::Transition,
            Self::Raw { .. } => FactKind::RawBinding,
            Self::English { .. } => FactKind::EnglishConfirmed,
            Self::Mixed { .. } => FactKind::MixedConfirmed,
            Self::Correction { .. } => FactKind::Correction,
        }
    }

    /// 事实归属的作用域。
    pub fn scope(&self) -> MemoryScope {
        match self {
            Self::Word { scope, .. }
            | Self::Sentence { scope, .. }
            | Self::Constructed { scope, .. }
            | Self::Transition { scope, .. }
            | Self::Raw { scope, .. }
            | Self::English { scope, .. }
            | Self::Mixed { scope, .. }
            | Self::Correction { scope, .. } => *scope,
        }
    }

    /// 这条事实是否与待删除的词面有关(用于按词条删除与墓碑恢复)。
    fn mentions_word(&self, word: &str) -> bool {
        match self {
            Self::Word { word: surface, .. }
            | Self::Raw { word: surface, .. }
            | Self::English { word: surface, .. }
            | Self::Correction { word: surface, .. } => surface == word,
            Self::Transition { previous, next, .. } => previous == word || next == word,
            Self::Sentence { text, .. }
            | Self::Constructed { text, .. }
            | Self::Mixed { text, .. } => text == word || text.contains(word),
        }
    }
}

// ---------------------------------------------------------------------------
// 墓碑与持久状态
// ---------------------------------------------------------------------------

/// 精确撤回与删除留下的墓碑。
///
/// * `revoked_commits`:按 [`CommitId`] 撤回的事件,恢复时先丢弃。
/// * `deleted_words`:按词条删除,恢复时丢弃同作用域内任何关联派生事实。
/// * `deleted_scopes`:按作用域删除。
/// * `clear_epoch`:清空代次;代次更早的事件一律拒绝。
///
/// 墓碑优先于普通事件生效,这是崩溃恢复的铁律(规格 4.11)。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct Tombstones {
    revoked_commits: BTreeSet<CommitId>,
    /// 词条 → 删除时的整理序号水位线;只否决水位线之前入队的事件。
    deleted_words: BTreeMap<MemoryScope, BTreeMap<String, u64>>,
    /// 作用域 → 删除时的整理序号水位线。
    deleted_scopes: BTreeMap<MemoryScope, u64>,
    clear_epoch: u64,
}

impl Tombstones {
    /// 是否没有任何墓碑。
    pub fn is_empty(&self) -> bool {
        self.revoked_commits.is_empty()
            && self.deleted_words.is_empty()
            && self.deleted_scopes.is_empty()
            && self.clear_epoch == 0
    }

    /// 已撤回的提交身份。
    pub fn revoked_commits(&self) -> &BTreeSet<CommitId> {
        &self.revoked_commits
    }

    /// 按作用域记录的词条墓碑与删除水位线。
    pub fn deleted_words(&self) -> &BTreeMap<MemoryScope, BTreeMap<String, u64>> {
        &self.deleted_words
    }

    /// 已删除的作用域与删除水位线。
    pub fn deleted_scopes(&self) -> &BTreeMap<MemoryScope, u64> {
        &self.deleted_scopes
    }

    /// 墓碑里出现过的最大整理序号水位线。
    pub(crate) fn max_watermark(&self) -> u64 {
        let words = self
            .deleted_words
            .values()
            .flat_map(|entries| entries.values().copied())
            .max()
            .unwrap_or(0);
        let scopes = self.deleted_scopes.values().copied().max().unwrap_or(0);
        words.max(scopes)
    }

    /// 清空代次。
    pub const fn clear_epoch(&self) -> u64 {
        self.clear_epoch
    }

    /// 某提交是否已被撤回。
    pub fn revokes(&self, commit: CommitId) -> bool {
        self.revoked_commits.contains(&commit)
    }

    /// 某条事实是否被词条/作用域墓碑否决。
    ///
    /// `event_seq` 是该事实所属事件的入队序号:只有删除水位线及之前的事件
    /// 被否决,删除之后的新学习不受影响。这样既不会让旧快照复活已删内容,
    /// 也允许用户重新明确选择同一个词。
    pub fn blocks(&self, key: &FactKey, event_seq: u64) -> bool {
        let scope = key.scope();
        if let Some(&watermark) = self.deleted_scopes.get(&scope)
            && event_seq <= watermark
        {
            return true;
        }
        match self.deleted_words.get(&scope) {
            Some(words) => words
                .iter()
                .any(|(word, &watermark)| event_seq <= watermark && key.mentions_word(word)),
            None => false,
        }
    }

    /// 合并另一份墓碑(加载独立墓碑文件时使用);取并集与最大代次。
    pub fn merge(&mut self, other: &Self) {
        self.revoked_commits
            .extend(other.revoked_commits.iter().copied());
        for (scope, words) in &other.deleted_words {
            let target = self.deleted_words.entry(*scope).or_default();
            for (word, &watermark) in words {
                let entry = target.entry(word.clone()).or_insert(watermark);
                *entry = (*entry).max(watermark);
            }
        }
        for (scope, &watermark) in &other.deleted_scopes {
            let entry = self.deleted_scopes.entry(*scope).or_insert(watermark);
            *entry = (*entry).max(watermark);
        }
        self.clear_epoch = self.clear_epoch.max(other.clear_epoch);
    }

    /// 记录一次精确撤回。
    pub(crate) fn record_revoke(&mut self, commit: CommitId) {
        if commit.is_assigned() {
            self.revoked_commits.insert(commit);
        }
    }

    /// 记录一次按词条删除;空词面忽略,水位线取删除时已分配的最大序号。
    pub(crate) fn record_deleted_word(&mut self, scope: MemoryScope, word: &str, watermark: u64) {
        if word.is_empty() {
            return;
        }
        let entry = self
            .deleted_words
            .entry(scope)
            .or_default()
            .entry(word.to_owned())
            .or_insert(watermark);
        *entry = (*entry).max(watermark);
    }

    /// 记录一次按作用域删除。
    pub(crate) fn record_deleted_scope(&mut self, scope: MemoryScope, watermark: u64) {
        let entry = self.deleted_scopes.entry(scope).or_insert(watermark);
        *entry = (*entry).max(watermark);
    }

    /// 清空全部删除墓碑:清空记忆会推进清空代次,旧事件已被代次否决,
    /// 这里不再保留词条/作用域水位线,以免阻止清空后的新学习。
    pub(crate) fn clear_deletions(&mut self) {
        self.deleted_words.clear();
        self.deleted_scopes.clear();
    }

    /// 记录清空代次(只前进)。
    pub(crate) fn set_clear_epoch(&mut self, epoch: u64) {
        self.clear_epoch = self.clear_epoch.max(epoch);
    }
}

/// 可持久化的整理器状态:稳定事件、墓碑、防重放表与修订号。
///
/// 快照层只编码这份状态;派生证据与只读索引在恢复时按确定性顺序重建。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct ConsolidatorState {
    pub revision: MemoryRevision,
    /// 当前整理代次;清空记忆时递增。
    pub epoch: u64,
    /// 已生效的稳定事件,按 [`CommitId`] 排序。
    pub events: BTreeMap<CommitId, StableEvent>,
    pub tombstones: Tombstones,
    /// 已处理提交身份;重放这些身份绝不重复累加。
    pub replay: BTreeSet<CommitId>,
}

/// 恢复时先应用墓碑产生的计数。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct RecoveryReport {
    /// 因提交墓碑被丢弃的已生效事件数。
    pub revoked_events: u32,
    /// 因清空代次被丢弃的过期事件数。
    pub stale_events: u32,
}

impl ConsolidatorState {
    /// **崩溃恢复铁律**:先应用全部墓碑,再由调用方重建只读索引。
    ///
    /// 返回被墓碑丢弃的事件计数;这一步绝不修改墓碑内容。
    pub fn apply_tombstones(&mut self) -> RecoveryReport {
        let revoked = &self.tombstones.revoked_commits;
        let clear_epoch = self.tombstones.clear_epoch;
        let mut report = RecoveryReport::default();
        self.events.retain(|commit, event| {
            if revoked.contains(commit) {
                report.revoked_events = report.revoked_events.saturating_add(1);
                false
            } else if event.epoch < clear_epoch {
                report.stale_events = report.stale_events.saturating_add(1);
                false
            } else {
                true
            }
        });
        report
    }

    /// 应用墓碑后按事件顺序重建派生证据与只读索引(恢复入口)。
    pub fn recover(self) -> (Consolidator, RecoveryReport) {
        let mut state = self;
        let report = state.apply_tombstones();
        (Consolidator::restore(state), report)
    }
}

// ---------------------------------------------------------------------------
// 派生证据与晋升
// ---------------------------------------------------------------------------

/// 一条派生事实的证据统计。所有类别独立累计,绝不互相借用。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct FactEvidence {
    kind: FactKind,
    /// 独立确认次数(同一提交重放不计;同会话同一秒的连续重复提交不计)。
    pub confirmations: u32,
    /// 出现过的会话集合,只用于跨会话判断。
    pub sessions: BTreeSet<u64>,
    pub first_seen: u64,
    pub last_seen: u64,
    last_session: Option<u64>,
    last_at: Option<u64>,
}

impl FactEvidence {
    fn new(kind: FactKind) -> Self {
        Self {
            kind,
            confirmations: 0,
            sessions: BTreeSet::new(),
            first_seen: 0,
            last_seen: 0,
            last_session: None,
            last_at: None,
        }
    }

    /// 事实类别。
    pub const fn kind(&self) -> FactKind {
        self.kind
    }

    /// 是否达到首版晋升门槛(规格 4.10)。
    ///
    /// * 既有普通词:延续记忆曲线,首次确认即进入索引。
    /// * 新词序:至少 2 次可证明连续写回。
    /// * 新自动组合:至少 3 次独立确认且跨至少 2 个会话。
    /// * 显式整句、英文与混合确认:显式动作,首次即晋升。
    /// * 原串:至少 2 次确认。
    /// * 纠正:只作为词条上的纠正证据,不单独晋升。
    pub fn is_promoted(&self) -> bool {
        match self.kind {
            FactKind::ExplicitWord
            | FactKind::ExplicitSentence
            | FactKind::EnglishConfirmed
            | FactKind::MixedConfirmed => self.confirmations >= 1,
            FactKind::Transition => self.confirmations >= MIN_TRANSITION_CONFIRMATIONS,
            FactKind::ConstructedPhrase => {
                self.confirmations >= MIN_CONSTRUCTED_CONFIRMATIONS
                    && self.sessions.len() >= MIN_CONSTRUCTED_SESSIONS
            }
            FactKind::RawBinding => self.confirmations >= MIN_RAW_CONFIRMATIONS,
            FactKind::Correction => false,
        }
    }
}

// ---------------------------------------------------------------------------
// 只读快照
// ---------------------------------------------------------------------------

/// 晋升后的自动组合表达。T11 索引没有独立短语表,由快照单独提供
/// 有界、确定性的只读列表;不参与任何排序加分。
#[derive(Clone, Debug, Eq, PartialEq, PartialOrd, Ord)]
pub struct ConstructedPhraseMemory {
    pub text: String,
    pub confirmations: u32,
    pub sessions: u32,
    pub first_seen: u64,
    pub last_seen: u64,
}

/// 一次整理产出的不可变索引集合。
///
/// 全局索引始终存在(可以为空);分域索引按 [`ScopeId`] 隔离,
/// 不存在任何从分域复制到全局的路径。
#[derive(Debug)]
pub struct IndexSnapshot {
    revision: MemoryRevision,
    global: Arc<MemoryIndex>,
    domains: BTreeMap<ScopeId, Arc<MemoryIndex>>,
    constructed: BTreeMap<MemoryScope, Vec<ConstructedPhraseMemory>>,
}

impl IndexSnapshot {
    /// 空的全局索引集合。
    pub fn empty(revision: MemoryRevision) -> Self {
        Self {
            revision,
            global: Arc::new(MemoryIndexBuilder::new(revision, MemoryScope::Global).build()),
            domains: BTreeMap::new(),
            constructed: BTreeMap::new(),
        }
    }

    /// 这份快照的不可变修订号。
    pub const fn revision(&self) -> MemoryRevision {
        self.revision
    }

    /// 全局只读索引。
    pub fn global(&self) -> &MemoryIndex {
        &self.global
    }

    /// 全局索引的共享句柄,供热路径快照槽传递。
    pub fn global_arc(&self) -> Arc<MemoryIndex> {
        Arc::clone(&self.global)
    }

    /// 某个分域的只读索引;未出现过的分域返回 `None`。
    pub fn domain(&self, scope: ScopeId) -> Option<&MemoryIndex> {
        self.domains.get(&scope).map(Arc::as_ref)
    }

    /// 某个分域索引的共享句柄。
    pub fn domain_arc(&self, scope: ScopeId) -> Option<Arc<MemoryIndex>> {
        self.domains.get(&scope).cloned()
    }

    /// 已出现的分域标识,按确定性顺序。
    pub fn domain_ids(&self) -> impl Iterator<Item = ScopeId> + '_ {
        self.domains.keys().copied()
    }

    /// 晋升后的自动组合,只返回该作用域自己的条目。
    pub fn constructed_phrases(&self, scope: MemoryScope) -> &[ConstructedPhraseMemory] {
        self.constructed.get(&scope).map_or(&[], Vec::as_slice)
    }

    /// 全局与全部分域索引的条目总数。
    pub fn entry_count(&self) -> usize {
        self.global.entry_count()
            + self
                .domains
                .values()
                .map(|index| index.entry_count())
                .sum::<usize>()
    }

    /// 所有索引是否全空。
    pub fn is_empty(&self) -> bool {
        self.global.is_empty()
            && self.domains.values().all(|index| index.is_empty())
            && self.constructed.values().all(Vec::is_empty)
    }
}

// ---------------------------------------------------------------------------
// Inbox 与整理器
// ---------------------------------------------------------------------------

/// 入队结果。敏感事件在进入可持久化队列之前就被拒绝。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum EnqueueOutcome {
    Queued,
    Duplicate,
    Sensitive,
    Overload,
    Invalid,
}

/// 控制命令。它们走独立通道,绝不与普通稳定事件争容量。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ControlCommand {
    Revoke { commit: CommitId },
    DeleteWord { scope: MemoryScope, word: String },
    DeleteScope { scope: MemoryScope },
    ClearAll,
}

/// 控制命令入队结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ControlOutcome {
    Queued,
    /// 控制队列满时立即就地执行,仍然零丢失。
    AppliedInline,
}

/// 整理过程的累计计数。只有数字,不含任何文本诊断。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct InboxCounters {
    pub stable_accepted: u64,
    pub stable_overload_dropped: u64,
    pub sensitive_dropped: u64,
    pub duplicate_dropped: u64,
    pub invalid_dropped: u64,
    pub control_accepted: u64,
    pub control_inline: u64,
}

/// 一次整理步进的结果。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct StepReport {
    pub controls_applied: u32,
    pub events_applied: u32,
    pub events_skipped_sensitive: u32,
    pub events_skipped_duplicate: u32,
    pub events_skipped_stale: u32,
    /// 缺少连续写回证明而被跳过的词序事实数。
    pub transitions_unproven: u32,
    /// 墓碑/清空直接回收的事件数。
    pub reclaimed: u32,
    pub changed: bool,
    pub revision: MemoryRevision,
}

/// 确定性增量整理器。
///
/// 单写者模型:所有变更方法都取 `&mut self`;发布出去的是不可变
/// [`Arc<IndexSnapshot>`],热路径只读。
#[derive(Debug)]
pub struct Consolidator {
    events: BTreeMap<CommitId, StableEvent>,
    evidence: BTreeMap<FactKey, FactEvidence>,
    tombstones: Tombstones,
    replay: BTreeSet<CommitId>,
    stable_queue: VecDeque<StableEvent>,
    queued_commits: BTreeSet<CommitId>,
    control_queue: VecDeque<ControlCommand>,
    revision: MemoryRevision,
    epoch: u64,
    next_seq: u64,
    counters: InboxCounters,
    published: Arc<IndexSnapshot>,
}

impl Default for Consolidator {
    fn default() -> Self {
        Self::new()
    }
}

impl Consolidator {
    /// 空整理器。
    pub fn new() -> Self {
        let revision = MemoryRevision(0);
        Self {
            events: BTreeMap::new(),
            evidence: BTreeMap::new(),
            tombstones: Tombstones::default(),
            replay: BTreeSet::new(),
            stable_queue: VecDeque::new(),
            queued_commits: BTreeSet::new(),
            control_queue: VecDeque::new(),
            revision,
            epoch: 0,
            next_seq: 1,
            counters: InboxCounters::default(),
            published: Arc::new(IndexSnapshot::empty(revision)),
        }
    }

    /// 从持久状态恢复。
    ///
    /// 顺序固定:先应用全部墓碑,再按 [`CommitId`] 线性顺序重放事件,
    /// 最后生成只读索引。任何被墓碑否决的事实都不会进入索引。
    pub fn restore(mut state: ConsolidatorState) -> Self {
        state.apply_tombstones();
        let revision = state.revision;
        let mut consolidator = Self::new();
        consolidator.revision = revision;
        consolidator.epoch = state.epoch.max(state.tombstones.clear_epoch);
        consolidator.tombstones = state.tombstones;
        consolidator.events = state.events;
        consolidator.next_seq = consolidator
            .events
            .values()
            .map(|event| event.seq)
            .max()
            .unwrap_or(0)
            .max(consolidator.tombstones.max_watermark())
            .saturating_add(1);
        consolidator.replay = state.replay;
        consolidator
            .replay
            .extend(consolidator.events.keys().copied());
        consolidator.prune_replay();
        consolidator.rebuild_evidence();
        consolidator.publish();
        consolidator
    }

    /// 导出可持久化状态(不含索引与队列)。
    pub fn export_state(&self) -> ConsolidatorState {
        ConsolidatorState {
            revision: self.revision,
            epoch: self.epoch,
            events: self.events.clone(),
            tombstones: self.tombstones.clone(),
            replay: self.replay.clone(),
        }
    }

    /// 当前不可变快照;每次状态变化后原子替换。
    pub fn snapshot(&self) -> Arc<IndexSnapshot> {
        Arc::clone(&self.published)
    }

    /// 当前修订号。
    pub const fn revision(&self) -> MemoryRevision {
        self.revision
    }

    /// 当前整理代次。
    pub const fn epoch(&self) -> u64 {
        self.epoch
    }

    /// 只读墓碑。
    pub const fn tombstones(&self) -> &Tombstones {
        &self.tombstones
    }

    /// 累计计数。
    pub const fn counters(&self) -> InboxCounters {
        self.counters
    }

    /// 普通队列中待整理的事件数。
    pub fn queued_stable(&self) -> usize {
        self.stable_queue.len()
    }

    /// 控制通路中待执行的命令数。
    pub fn queued_controls(&self) -> usize {
        self.control_queue.len()
    }

    /// 已生效事件数。
    pub fn event_count(&self) -> usize {
        self.events.len()
    }

    /// 派生事实数。
    pub fn evidence_count(&self) -> usize {
        self.evidence.len()
    }

    /// 普通稳定事件入队。
    ///
    /// 流程与规格 4.9 一致:结构校验 → 幂等去重 → 敏感过滤 → 容量检查。
    /// 控制命令不受这里的容量影响。
    pub fn enqueue_stable(&mut self, event: StableEvent) -> EnqueueOutcome {
        if !event.is_valid() {
            self.counters.invalid_dropped = self.counters.invalid_dropped.saturating_add(1);
            return EnqueueOutcome::Invalid;
        }
        if self.replay.contains(&event.commit)
            || self.events.contains_key(&event.commit)
            || self.queued_commits.contains(&event.commit)
            || self.tombstones.revokes(event.commit)
        {
            self.counters.duplicate_dropped = self.counters.duplicate_dropped.saturating_add(1);
            return EnqueueOutcome::Duplicate;
        }
        if event.is_sensitive() {
            self.counters.sensitive_dropped = self.counters.sensitive_dropped.saturating_add(1);
            return EnqueueOutcome::Sensitive;
        }
        if self.stable_queue.len() >= MAX_STABLE_QUEUE {
            self.counters.stable_overload_dropped =
                self.counters.stable_overload_dropped.saturating_add(1);
            return EnqueueOutcome::Overload;
        }

        let mut event = event;
        event.epoch = self.epoch;
        event.seq = self.next_seq;
        self.next_seq = self.next_seq.saturating_add(1);
        self.queued_commits.insert(event.commit);
        self.stable_queue.push_back(event);
        self.counters.stable_accepted = self.counters.stable_accepted.saturating_add(1);
        EnqueueOutcome::Queued
    }

    /// 控制命令入队。容量满时就地执行,绝不丢弃。
    pub fn enqueue_control(&mut self, command: ControlCommand) -> ControlOutcome {
        self.counters.control_accepted = self.counters.control_accepted.saturating_add(1);
        if self.control_queue.len() < MAX_CONTROL_QUEUE {
            self.control_queue.push_back(command);
            return ControlOutcome::Queued;
        }
        let effect = self.apply_control(command);
        self.counters.control_inline = self.counters.control_inline.saturating_add(1);
        if effect.changed {
            self.rebuild_evidence();
            self.bump_revision();
            self.publish();
        }
        ControlOutcome::AppliedInline
    }

    /// 按事件预算步进整理。控制通路总是先执行,`max_events == 0` 时只做控制。
    ///
    /// 每步最多推进一个 [`MemoryRevision`],可在任意事件边界中断。
    pub fn step(&mut self, max_events: usize) -> StepReport {
        let mut report = StepReport::default();
        let mut changed = false;

        while let Some(command) = self.control_queue.pop_front() {
            let effect = self.apply_control(command);
            report.controls_applied = report.controls_applied.saturating_add(1);
            report.reclaimed = report.reclaimed.saturating_add(effect.reclaimed);
            changed |= effect.changed;
        }
        if changed {
            self.rebuild_evidence();
        }

        let mut applied = 0usize;
        while applied < max_events {
            let Some(event) = self.stable_queue.pop_front() else {
                break;
            };
            self.queued_commits.remove(&event.commit);
            if self.apply_stable(event, &mut report) {
                applied += 1;
                changed = true;
            }
        }

        report.events_applied = applied as u32;
        if changed {
            self.bump_revision();
            self.publish();
        }
        report.changed = changed;
        report.revision = self.revision;
        report
    }

    /// 应用一条稳定事件;返回是否真正生效。
    fn apply_stable(&mut self, event: StableEvent, report: &mut StepReport) -> bool {
        if event.epoch < self.tombstones.clear_epoch {
            report.events_skipped_stale = report.events_skipped_stale.saturating_add(1);
            return false;
        }
        if !event.is_valid() {
            self.counters.invalid_dropped = self.counters.invalid_dropped.saturating_add(1);
            return false;
        }
        if self.replay.contains(&event.commit)
            || self.events.contains_key(&event.commit)
            || self.tombstones.revokes(event.commit)
        {
            report.events_skipped_duplicate = report.events_skipped_duplicate.saturating_add(1);
            return false;
        }
        if event.is_sensitive() {
            report.events_skipped_sensitive = report.events_skipped_sensitive.saturating_add(1);
            self.counters.sensitive_dropped = self.counters.sensitive_dropped.saturating_add(1);
            return false;
        }

        let commit = event.commit;
        let keys = collect_fact_keys(&event, &self.tombstones, report);
        self.replay.insert(commit);
        self.events.insert(commit, event);
        self.prune_replay();

        if let Some(event) = self.events.get(&commit) {
            for key in keys {
                add_evidence(&mut self.evidence, key, event);
            }
        }
        true
    }

    /// 执行一条控制命令。调用方负责在批末重建证据与修订号。
    fn apply_control(&mut self, command: ControlCommand) -> ControlEffect {
        match command {
            ControlCommand::Revoke { commit } => {
                let removed = self.events.remove(&commit).is_some();
                let cancelled = self.cancel_queued(commit);
                self.tombstones.record_revoke(commit);
                self.replay.insert(commit);
                self.prune_replay();
                ControlEffect {
                    changed: true,
                    reclaimed: u32::from(removed) + u32::from(cancelled),
                }
            }
            ControlCommand::DeleteWord { scope, word } => {
                if word.is_empty() {
                    return ControlEffect::default();
                }
                let watermark = self.next_seq.saturating_sub(1);
                self.tombstones.record_deleted_word(scope, &word, watermark);
                ControlEffect {
                    changed: true,
                    reclaimed: 0,
                }
            }
            ControlCommand::DeleteScope { scope } => {
                let watermark = self.next_seq.saturating_sub(1);
                self.tombstones.record_deleted_scope(scope, watermark);
                ControlEffect {
                    changed: true,
                    reclaimed: 0,
                }
            }
            ControlCommand::ClearAll => {
                self.epoch = self.epoch.saturating_add(1);
                self.tombstones.set_clear_epoch(self.epoch);
                let mut reclaimed = 0u32;
                for commit in std::mem::take(&mut self.events).into_keys() {
                    self.replay.insert(commit);
                    reclaimed = reclaimed.saturating_add(1);
                }
                for event in self.stable_queue.drain(..) {
                    self.replay.insert(event.commit);
                    reclaimed = reclaimed.saturating_add(1);
                }
                // 清空时被取消的排队事件同样计入防重放,旧提交不能复活。
                self.replay.extend(std::mem::take(&mut self.queued_commits));
                self.tombstones.clear_deletions();
                self.evidence.clear();
                self.prune_replay();
                ControlEffect {
                    changed: true,
                    reclaimed,
                }
            }
        }
    }

    /// 取消仍在普通队列里的同一提交;返回是否真的移除。
    fn cancel_queued(&mut self, commit: CommitId) -> bool {
        let Some(index) = self
            .stable_queue
            .iter()
            .position(|event| event.commit == commit)
        else {
            return false;
        };
        if self.stable_queue.remove(index).is_some() {
            self.queued_commits.remove(&commit);
            true
        } else {
            false
        }
    }

    /// 应用墓碑后按事件顺序重建全部派生证据。
    fn rebuild_evidence(&mut self) {
        self.evidence.clear();
        let events = std::mem::take(&mut self.events);
        let mut report = StepReport::default();
        for event in events.values() {
            if event.epoch < self.tombstones.clear_epoch {
                continue;
            }
            if self.tombstones.revokes(event.commit) || !event.is_valid() || event.is_sensitive() {
                continue;
            }
            let keys = collect_fact_keys(event, &self.tombstones, &mut report);
            for key in keys {
                add_evidence(&mut self.evidence, key, event);
            }
        }
        self.events = events;
    }

    fn bump_revision(&mut self) {
        self.revision = self.revision.next();
    }

    fn prune_replay(&mut self) {
        while self.replay.len() > MAX_REPLAY_IDS {
            let Some(first) = self.replay.iter().next().copied() else {
                break;
            };
            self.replay.remove(&first);
        }
    }

    /// 重建只读索引并原子发布。
    fn publish(&mut self) {
        self.published = Arc::new(self.build_indexes());
    }

    fn build_indexes(&self) -> IndexSnapshot {
        let mut builders: BTreeMap<MemoryScope, MemoryIndexBuilder> = BTreeMap::new();
        let mut constructed: BTreeMap<MemoryScope, Vec<ConstructedPhraseMemory>> = BTreeMap::new();

        for (key, evidence) in &self.evidence {
            if !evidence.is_promoted() {
                continue;
            }
            let scope = key.scope();
            // 会话短期事实不进入长期索引;Global 与 Domain 严格分开。
            if matches!(scope, MemoryScope::Session(_)) {
                continue;
            }
            let builder = builders
                .entry(scope)
                .or_insert_with(|| MemoryIndexBuilder::new(self.revision, scope));

            match key {
                FactKey::Word {
                    key: learn, word, ..
                } => {
                    let (correction_count, correction_last) = self
                        .correction_for(scope, learn, word)
                        .map_or((0, 0), |evidence| {
                            (evidence.confirmations, evidence.last_seen)
                        });
                    let entry = WordMemory::new(
                        word,
                        evidence.confirmations,
                        stability_days(evidence.confirmations),
                        evidence.last_seen,
                    )
                    .with_correction(correction_count, correction_last);
                    builder.push_word(learn, entry);
                }
                FactKey::Raw { typed, word, .. } => {
                    let entry = RawMemory::new(
                        word,
                        evidence.confirmations,
                        stability_days(evidence.confirmations),
                        evidence.last_seen,
                    );
                    builder.push_raw(typed, entry);
                }
                FactKey::Transition { previous, next, .. } => {
                    let entry = TransitionMemory::new(
                        next,
                        evidence.confirmations,
                        stability_days(evidence.confirmations),
                        evidence.last_seen,
                    );
                    builder.push_transition(previous, entry);
                }
                FactKey::Sentence {
                    key: learn, text, ..
                } => {
                    let entry =
                        WholeConfirmation::new(text, evidence.confirmations, evidence.last_seen);
                    builder.push_whole(learn, entry);
                }
                FactKey::Constructed { text, .. } => {
                    constructed
                        .entry(scope)
                        .or_default()
                        .push(ConstructedPhraseMemory {
                            text: text.clone(),
                            confirmations: evidence.confirmations,
                            sessions: evidence.sessions.len() as u32,
                            first_seen: evidence.first_seen,
                            last_seen: evidence.last_seen,
                        });
                }
                // T11 索引没有英文/混合/纠正分区;只保留独立证据。
                FactKey::English { .. } | FactKey::Mixed { .. } | FactKey::Correction { .. } => {}
            }
        }

        for entries in constructed.values_mut() {
            entries.sort_by(|left, right| {
                right
                    .confirmations
                    .cmp(&left.confirmations)
                    .then_with(|| right.last_seen.cmp(&left.last_seen))
                    .then_with(|| left.text.cmp(&right.text))
            });
            entries.truncate(MAX_CONSTRUCTED_PER_SCOPE);
        }

        let global = builders
            .remove(&MemoryScope::Global)
            .map(MemoryIndexBuilder::build)
            .unwrap_or_else(|| MemoryIndexBuilder::new(self.revision, MemoryScope::Global).build());
        let mut domains = BTreeMap::new();
        for (scope, builder) in builders {
            if let MemoryScope::Domain(id) = scope {
                domains.insert(id, Arc::new(builder.build()));
            }
        }

        IndexSnapshot {
            revision: self.revision,
            global: Arc::new(global),
            domains,
            constructed,
        }
    }

    fn correction_for(&self, scope: MemoryScope, key: &str, word: &str) -> Option<&FactEvidence> {
        self.evidence.get(&FactKey::Correction {
            scope,
            key: key.to_owned(),
            word: word.to_owned(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default)]
struct ControlEffect {
    changed: bool,
    reclaimed: u32,
}

/// 首版稳定度只按确认次数取值,不新增可调参数;证据权重留给 T13。
fn stability_days(confirmations: u32) -> f64 {
    f64::from(confirmations.max(1))
}

fn collect_fact_keys(
    event: &StableEvent,
    tombstones: &Tombstones,
    report: &mut StepReport,
) -> BTreeSet<FactKey> {
    let mut keys = BTreeSet::new();
    for fact in &event.facts {
        if matches!(fact, MemoryFact::Transition { .. }) && !event.continuity_proven {
            report.transitions_unproven = report.transitions_unproven.saturating_add(1);
            continue;
        }
        let key = FactKey::from_fact(event.scope, fact);
        if tombstones.blocks(&key, event.seq) {
            continue;
        }
        keys.insert(key);
    }
    keys
}

fn add_evidence(evidence: &mut BTreeMap<FactKey, FactEvidence>, key: FactKey, event: &StableEvent) {
    let kind = key.kind();
    let entry = evidence
        .entry(key)
        .or_insert_with(|| FactEvidence::new(kind));

    // 同一会话、同一秒内的连续重复提交(长按、自动重试)只算一次证据。
    if entry.last_session == Some(event.session)
        && entry.last_at == Some(event.at)
        && entry.confirmations > 0
    {
        return;
    }

    entry.confirmations = entry.confirmations.saturating_add(1);
    if entry.sessions.len() < MAX_SESSIONS_PER_FACT {
        entry.sessions.insert(event.session);
    }
    if entry.confirmations == 1 {
        entry.first_seen = event.at;
    } else {
        entry.first_seen = entry.first_seen.min(event.at);
    }
    entry.last_seen = entry.last_seen.max(event.at);
    entry.last_session = Some(event.session);
    entry.last_at = Some(event.at);
}

#[cfg(test)]
mod tests {
    use super::*;

    const NOW: u64 = 1_900_000_000;
    const SESSION_A: u64 = 11;
    const SESSION_B: u64 = 12;

    fn commit(counter: u64) -> CommitId {
        CommitId {
            instance: 0x5eed,
            counter,
        }
    }

    fn event(
        counter: u64,
        session: u64,
        scope: MemoryScope,
        facts: Vec<MemoryFact>,
    ) -> StableEvent {
        StableEvent::new(commit(counter), session, scope, NOW + counter, facts)
    }

    fn word_event(
        counter: u64,
        session: u64,
        scope: MemoryScope,
        key: &str,
        word: &str,
    ) -> StableEvent {
        event(
            counter,
            session,
            scope,
            vec![MemoryFact::Word {
                key: key.to_owned(),
                word: word.to_owned(),
            }],
        )
    }

    fn words(snapshot: &IndexSnapshot, key: &str) -> Vec<String> {
        snapshot
            .global()
            .words(key)
            .iter()
            .map(|entry| entry.word.clone())
            .collect()
    }

    #[test]
    fn sensitive_content_is_classified_before_the_queue() {
        for text in [
            "密码是 abc123",
            "登录验证码 837462",
            "13800138000",
            "11010519491231002X",
            "6222 0212 3456 7890",
            "user@example.com",
            "https://example.com/a",
            "C:\\Users\\secret\\note.txt",
            "sk-abcdefghijklmnopqrstuvwx",
            "ghp_0123456789abcdef0123456789abcdef",
            "Bearer abcdefghijklmnop",
            "aB3dE5fG7hJ9kL1mN3pQ5r",
            "0123456789abcdef0123456789abcdef",
        ] {
            assert!(
                is_sensitive(text),
                "应拦截高风险内容: {text:?} -> {:?}",
                classify_sensitive(text)
            );
        }
        for text in ["你好", "nihao", "你好世界", "这一版", "2024年", "v1.2.3"] {
            assert!(!is_sensitive(text), "不应误伤普通词面: {text:?}");
        }
        assert_eq!(
            classify_sensitive("13800138000"),
            Some(SensitiveKind::DigitRun)
        );
        assert_eq!(
            classify_sensitive("user@example.com"),
            Some(SensitiveKind::Email)
        );
        assert_eq!(
            classify_sensitive("https://example.com"),
            Some(SensitiveKind::Url)
        );
        assert_eq!(
            classify_sensitive("C:\\tmp\\a.txt"),
            Some(SensitiveKind::FilePath)
        );
    }

    #[test]
    fn sensitive_events_never_enter_the_queue() {
        let mut consolidator = Consolidator::new();
        let event = word_event(1, SESSION_A, MemoryScope::Global, "mi", "密码是123456");
        assert_eq!(
            consolidator.enqueue_stable(event),
            EnqueueOutcome::Sensitive
        );
        assert_eq!(consolidator.queued_stable(), 0);
        assert_eq!(consolidator.counters().sensitive_dropped, 1);
        assert!(consolidator.snapshot().is_empty());
    }

    #[test]
    fn replaying_the_same_commit_never_double_counts() {
        let mut consolidator = Consolidator::new();
        let event = word_event(1, SESSION_A, MemoryScope::Global, "ni", "你");
        assert_eq!(
            consolidator.enqueue_stable(event.clone()),
            EnqueueOutcome::Queued
        );
        assert_eq!(
            consolidator.enqueue_stable(event.clone()),
            EnqueueOutcome::Duplicate
        );
        consolidator.step(MAX_STABLE_QUEUE);
        assert_eq!(words(&consolidator.snapshot(), "ni"), ["你"]);
        assert_eq!(
            consolidator.enqueue_stable(event),
            EnqueueOutcome::Duplicate
        );
        consolidator.step(MAX_STABLE_QUEUE);
        let words = consolidator.snapshot();
        assert_eq!(words.global().words("ni")[0].uses, 1);
        assert_eq!(consolidator.counters().duplicate_dropped, 2);
    }

    #[test]
    fn transitions_need_two_proven_continuous_writebacks() {
        let transition = |counter: u64, session: u64, proven: bool| {
            event(
                counter,
                session,
                MemoryScope::Global,
                vec![MemoryFact::Transition {
                    previous: "你".to_owned(),
                    next: "好".to_owned(),
                }],
            )
            .with_continuity(proven)
        };
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(transition(1, SESSION_A, true));
        consolidator.step(MAX_STABLE_QUEUE);
        assert!(
            consolidator
                .snapshot()
                .global()
                .transition("你", "好")
                .is_none(),
            "单次词序不能晋升"
        );

        consolidator.enqueue_stable(transition(2, SESSION_B, true));
        consolidator.step(MAX_STABLE_QUEUE);
        let entry = consolidator
            .snapshot()
            .global()
            .transition("你", "好")
            .cloned()
            .unwrap();
        assert_eq!(entry.uses, MIN_TRANSITION_CONFIRMATIONS);

        // 没有连续写回证明的第三次不计证据。
        let report = {
            consolidator.enqueue_stable(transition(3, SESSION_A, false));
            consolidator.step(MAX_STABLE_QUEUE)
        };
        assert_eq!(report.transitions_unproven, 1);
        assert_eq!(
            consolidator
                .snapshot()
                .global()
                .transition("你", "好")
                .unwrap()
                .uses,
            MIN_TRANSITION_CONFIRMATIONS
        );
    }

    #[test]
    fn constructed_phrases_need_three_confirmations_across_two_sessions() {
        let constructed = |counter: u64, session: u64| {
            event(
                counter,
                session,
                MemoryScope::Global,
                vec![MemoryFact::Constructed {
                    text: "今天天气不错".to_owned(),
                }],
            )
        };
        let mut consolidator = Consolidator::new();
        for counter in 1..=3 {
            consolidator.enqueue_stable(constructed(counter, SESSION_A));
        }
        consolidator.step(MAX_STABLE_QUEUE);
        assert!(
            consolidator
                .snapshot()
                .constructed_phrases(MemoryScope::Global)
                .is_empty(),
            "三次确认都在同一会话,不能晋升"
        );

        consolidator.enqueue_stable(constructed(4, SESSION_B));
        consolidator.step(MAX_STABLE_QUEUE);
        let phrases = consolidator
            .snapshot()
            .constructed_phrases(MemoryScope::Global)
            .to_vec();
        assert_eq!(phrases.len(), 1);
        assert_eq!(phrases[0].confirmations, 4);
        assert_eq!(phrases[0].sessions, 2);
    }

    #[test]
    fn domains_never_promote_into_global_or_each_other() {
        let domain_a = MemoryScope::Domain(ScopeId(0x0a));
        let domain_b = MemoryScope::Domain(ScopeId(0x0b));
        assert!(domain_b.domain_id().is_some());
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, SESSION_A, domain_a, "ni", "你"));
        consolidator.enqueue_stable(word_event(2, SESSION_A, domain_a, "ni", "domain-only"));
        consolidator.step(MAX_STABLE_QUEUE);

        let snapshot = consolidator.snapshot();
        assert!(snapshot.global().is_empty(), "分域词条绝不复制到全局");
        assert!(words(&snapshot, "ni").is_empty());
        assert_eq!(snapshot.domain(ScopeId(0x0a)).unwrap().words("ni").len(), 2);
        assert!(snapshot.domain(ScopeId(0x0b)).is_none());
    }

    #[test]
    fn revoke_removes_only_that_commits_contribution_and_blocks_replay() {
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, SESSION_A, MemoryScope::Global, "ni", "你"));
        consolidator.enqueue_stable(word_event(2, SESSION_B, MemoryScope::Global, "ni", "你"));
        consolidator.step(MAX_STABLE_QUEUE);
        assert_eq!(consolidator.snapshot().global().words("ni")[0].uses, 2);

        assert_eq!(
            consolidator.enqueue_control(ControlCommand::Revoke { commit: commit(1) }),
            ControlOutcome::Queued
        );
        consolidator.step(MAX_STABLE_QUEUE);
        let snapshot = consolidator.snapshot();
        assert_eq!(snapshot.global().words("ni")[0].uses, 1);
        assert!(consolidator.tombstones().revokes(commit(1)));
        assert_eq!(
            consolidator.enqueue_stable(word_event(1, SESSION_A, MemoryScope::Global, "ni", "你")),
            EnqueueOutcome::Duplicate,
            "已撤回的提交重放绝不复活"
        );

        // 未知提交的撤回同样记为墓碑,并阻止之后到达的事件。
        consolidator.enqueue_control(ControlCommand::Revoke { commit: commit(99) });
        consolidator.step(MAX_STABLE_QUEUE);
        assert_eq!(
            consolidator.enqueue_stable(word_event(99, SESSION_A, MemoryScope::Global, "ni", "你")),
            EnqueueOutcome::Duplicate
        );

        consolidator.enqueue_control(ControlCommand::Revoke { commit: commit(2) });
        consolidator.step(MAX_STABLE_QUEUE);
        assert!(consolidator.snapshot().global().words("ni").is_empty());
    }

    #[test]
    fn delete_word_scope_and_clear_remove_all_derived_kinds() {
        let domain = MemoryScope::Domain(ScopeId(0x0c));
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(
            event(
                1,
                SESSION_A,
                MemoryScope::Global,
                vec![
                    MemoryFact::Word {
                        key: "ni".to_owned(),
                        word: "你".to_owned(),
                    },
                    MemoryFact::Raw {
                        typed: "ni".to_owned(),
                        word: "你".to_owned(),
                    },
                    MemoryFact::Transition {
                        previous: "你".to_owned(),
                        next: "好".to_owned(),
                    },
                ],
            )
            .with_continuity(true),
        );
        consolidator.enqueue_stable(
            event(
                2,
                SESSION_A,
                MemoryScope::Global,
                vec![MemoryFact::Transition {
                    previous: "你".to_owned(),
                    next: "好".to_owned(),
                }],
            )
            .with_continuity(true),
        );
        consolidator.enqueue_stable(word_event(3, SESSION_A, domain, "ni", "你"));
        consolidator.step(MAX_STABLE_QUEUE);
        assert_eq!(consolidator.snapshot().global().words("ni").len(), 1);
        assert!(consolidator.snapshot().domain(ScopeId(0x0c)).is_some());

        consolidator.enqueue_control(ControlCommand::DeleteWord {
            scope: MemoryScope::Global,
            word: "你".to_owned(),
        });
        consolidator.step(MAX_STABLE_QUEUE);
        let snapshot = consolidator.snapshot();
        assert!(snapshot.global().words("ni").is_empty());
        assert!(snapshot.global().raw_memories("ni").is_empty());
        assert!(snapshot.global().next_words("你").is_empty());
        assert_eq!(
            snapshot.domain(ScopeId(0x0c)).unwrap().words("ni").len(),
            1,
            "按词条删除只影响指定作用域"
        );

        consolidator.enqueue_control(ControlCommand::DeleteScope { scope: domain });
        consolidator.step(MAX_STABLE_QUEUE);
        assert!(consolidator.snapshot().domain(ScopeId(0x0c)).is_none());

        consolidator.enqueue_control(ControlCommand::ClearAll);
        consolidator.step(MAX_STABLE_QUEUE);
        assert!(consolidator.snapshot().is_empty());
        assert_eq!(
            consolidator.enqueue_stable(word_event(1, SESSION_A, MemoryScope::Global, "ni", "你")),
            EnqueueOutcome::Duplicate,
            "清空后旧提交不得复活"
        );

        // 清空之后的新提交属于新代次,可以重新学习。
        consolidator.enqueue_stable(word_event(100, SESSION_B, MemoryScope::Global, "ni", "你"));
        consolidator.step(MAX_STABLE_QUEUE);
        assert_eq!(words(&consolidator.snapshot(), "ni"), ["你"]);
    }

    #[test]
    fn clear_drops_queued_events_and_blocks_replay() {
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, SESSION_A, MemoryScope::Global, "ni", "你"));
        consolidator.enqueue_control(ControlCommand::ClearAll);
        consolidator.step(MAX_STABLE_QUEUE);
        assert_eq!(consolidator.queued_stable(), 0);
        assert!(consolidator.snapshot().is_empty());
        assert_eq!(
            consolidator.enqueue_stable(word_event(1, SESSION_A, MemoryScope::Global, "ni", "你")),
            EnqueueOutcome::Duplicate
        );
    }

    #[test]
    fn overload_drops_low_priority_events_but_never_controls() {
        let mut consolidator = Consolidator::new();
        for counter in 1..=MAX_STABLE_QUEUE as u64 {
            let event = word_event(
                counter,
                SESSION_A,
                MemoryScope::Global,
                "ni",
                &format!("词{counter}"),
            );
            assert_eq!(consolidator.enqueue_stable(event), EnqueueOutcome::Queued);
        }
        assert_eq!(consolidator.queued_stable(), MAX_STABLE_QUEUE);

        let overflow = word_event(
            MAX_STABLE_QUEUE as u64 + 1,
            SESSION_A,
            MemoryScope::Global,
            "ni",
            "溢出",
        );
        assert_eq!(
            consolidator.enqueue_stable(overflow),
            EnqueueOutcome::Overload
        );
        assert_eq!(consolidator.counters().stable_overload_dropped, 1);

        // 普通队列满时,高优先级撤回仍然入队并被执行。
        assert_eq!(
            consolidator.enqueue_control(ControlCommand::Revoke { commit: commit(1) }),
            ControlOutcome::Queued
        );
        let report = consolidator.step(0);
        assert_eq!(report.controls_applied, 1);
        assert!(consolidator.tombstones().revokes(commit(1)));
        assert_eq!(consolidator.queued_stable(), MAX_STABLE_QUEUE - 1);

        consolidator.enqueue_control(ControlCommand::ClearAll);
        consolidator.step(0);
        assert!(consolidator.snapshot().is_empty());
    }

    #[test]
    fn control_queue_overflow_applies_inline_instead_of_dropping() {
        let mut consolidator = Consolidator::new();
        for counter in 1..=MAX_CONTROL_QUEUE as u64 {
            consolidator.enqueue_control(ControlCommand::Revoke {
                commit: commit(counter),
            });
        }
        assert_eq!(consolidator.queued_controls(), MAX_CONTROL_QUEUE);
        assert_eq!(
            consolidator.enqueue_control(ControlCommand::Revoke {
                commit: commit(MAX_CONTROL_QUEUE as u64 + 1),
            }),
            ControlOutcome::AppliedInline
        );
        assert!(
            consolidator
                .tombstones()
                .revokes(commit(MAX_CONTROL_QUEUE as u64 + 1))
        );
        assert_eq!(consolidator.counters().control_inline, 1);
    }

    #[test]
    fn budgeted_steps_are_interruptible_and_revisions_only_move_forward() {
        let mut consolidator = Consolidator::new();
        for counter in 1..=5u64 {
            consolidator.enqueue_stable(word_event(
                counter,
                SESSION_A,
                MemoryScope::Global,
                "ni",
                &format!("词{counter}"),
            ));
        }
        let first = consolidator.step(2);
        assert!(first.changed);
        assert_eq!(first.events_applied, 2);
        assert_eq!(consolidator.queued_stable(), 3);
        let first_revision = first.revision;

        let second = consolidator.step(10);
        assert_eq!(second.events_applied, 3);
        assert_eq!(consolidator.queued_stable(), 0);
        assert!(second.revision > first_revision);
        assert_eq!(consolidator.snapshot().global().words("ni").len(), 5);
    }

    #[test]
    fn repeated_submission_within_the_same_second_is_one_evidence() {
        let mut consolidator = Consolidator::new();
        for counter in 1..=3u64 {
            consolidator.enqueue_stable(StableEvent::new(
                commit(counter),
                SESSION_A,
                MemoryScope::Global,
                NOW,
                vec![MemoryFact::Word {
                    key: "ni".to_owned(),
                    word: "你".to_owned(),
                }],
            ));
        }
        consolidator.step(MAX_STABLE_QUEUE);
        assert_eq!(consolidator.snapshot().global().words("ni")[0].uses, 1);
    }

    #[test]
    fn corrections_are_counted_separately_and_never_promote_alone() {
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, SESSION_A, MemoryScope::Global, "ni", "你"));
        consolidator.enqueue_stable(event(
            2,
            SESSION_B,
            MemoryScope::Global,
            vec![MemoryFact::Correction {
                key: "ni".to_owned(),
                word: "你".to_owned(),
            }],
        ));
        consolidator.step(MAX_STABLE_QUEUE);
        let snapshot = consolidator.snapshot();
        let entry = &snapshot.global().words("ni")[0];
        assert_eq!(entry.uses, 1);
        assert_eq!(entry.correction.count, 1);
        assert_eq!(consolidator.evidence_count(), 2);
    }

    #[test]
    fn session_scope_is_never_published() {
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(
            1,
            SESSION_A,
            MemoryScope::Session(7),
            "ni",
            "你",
        ));
        consolidator.step(MAX_STABLE_QUEUE);
        assert!(consolidator.snapshot().global().is_empty());
        assert!(consolidator.snapshot().domain_ids().next().is_none());
        assert_eq!(consolidator.evidence_count(), 1);
    }
}
