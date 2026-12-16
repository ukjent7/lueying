//! 提交归属:连续链与派生贡献账本(规格 2.4 / 2.7)。
//!
//! 本模块只保存**本 IME 自己写出的片段**的局部摘要与派生贡献描述,
//! 绝不保存完整宿主文档、左右文或任何可还原正文的指纹:
//!
//! * [`BoundarySummary`] 是提交片段逐 UTF-16 前缀的单向哈希,只用于在
//!   本地核对「宿主末尾是否仍是这段内容」以及部分删除后还剩多长;
//!   它随账本一起只活在内存里的精确窗口内,不进入任何持久化格式。
//! * [`ContinuityChain`] 维护连续提交锚点。焦点切换、未知选区、外部编辑/
//!   粘贴/跳转、宿主改写无法映射、隐私切换、作用域变化、ACK 丢失或断序
//!   都会断链(递增 `continuity_generation`)。断链只禁止跨片段学习与
//!   跨片段负反馈,不阻止任何正常输入。
//! * [`ProvenanceLedger`] 记录每个 [`CommitId`] 派生出的全部贡献条目,
//!   支持按提交精确撤回(完整删除)与部分删除撤回(只撤销整句、跨词词序
//!   与组合模板贡献,保留仍可证实的完整前缀片段)。所有撤回严格幂等:
//!   重复撤回、未知身份、旧代次撤回都不报错,也不会二次扣分。
//!
//! 60 秒与容量上限沿用规格 2.7 冻结的首版精确窗口;这里不新增可调参数。

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use crate::event::{CommitId, CompositionId, WithdrawCause};

/// 精确撤回窗口(秒)。与规格 2.7 的「写回后 60 秒」及
/// `lueying-core` 的待确认提交/误选窗口一致。
pub const PROVENANCE_RETENTION_SECS: u64 = 60;

/// 账本最多保留的提交数。超出时最老的记录按「已稳定」淘汰,之后只能
/// 依赖贡献账本之外的长期重放,不能再做逐条精确撤回。
pub const MAX_PROVENANCE_RECORDS: usize = 256;

/// 连续链最多保留的锚点数:够覆盖一次组合的多段提交与连续退格。
pub const MAX_CHAIN_ANCHORS: usize = 8;

/// 已撤回身份的墓碑上限。只为让重复撤回识别为「已处理」,不含正文。
const MAX_TOMBSTONES: usize = 512;

/// 单个提交片段最多记录的 UTF-16 前缀摘要数(与组合缓冲上限同量级)。
const MAX_PREFIX_DIGESTS: usize = 128;

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv_step(state: u64, unit: u16) -> u64 {
    let mut hash = state;
    for byte in unit.to_le_bytes() {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn hash_units(units: &[u16]) -> u64 {
    units
        .iter()
        .fold(FNV_OFFSET, |state, &unit| fnv_step(state, unit))
}

fn hash_bytes(bytes: &[u8]) -> u64 {
    bytes.iter().fold(FNV_OFFSET, |state, &byte| {
        (state ^ u64::from(byte)).wrapping_mul(FNV_PRIME)
    })
}

/// 提交片段的局部边界摘要。
///
/// 保存每个 UTF-16 前缀的单向哈希与片段长度;不含原文,也不含宿主左文。
/// 这样既能验证「文档末尾仍以这段提交结尾」,也能在部分删除后核对
/// 剩下的完整前缀。
#[derive(Clone, Debug, Default, Eq, PartialEq, Hash)]
pub struct BoundarySummary {
    utf16_len: u32,
    /// `prefixes[k - 1]` 是前 `k` 个 UTF-16 单元的哈希。
    prefixes: Vec<u64>,
}

impl BoundarySummary {
    /// 为一段本 IME 写出的文本生成摘要。超过 [`MAX_PREFIX_DIGESTS`] 的
    /// 尾部被截断,只保留能代表组合片段的前缀。
    pub fn of(text: &str) -> Self {
        let units: Vec<u16> = text.encode_utf16().take(MAX_PREFIX_DIGESTS).collect();
        let mut state = FNV_OFFSET;
        let mut prefixes = Vec::with_capacity(units.len());
        for &unit in &units {
            state = fnv_step(state, unit);
            prefixes.push(state);
        }
        Self {
            utf16_len: units.len() as u32,
            prefixes,
        }
    }

    /// 摘要覆盖的 UTF-16 长度。
    pub fn utf16_len(&self) -> u32 {
        self.utf16_len
    }

    /// 空片段没有可验证边界。
    pub fn is_empty(&self) -> bool {
        self.utf16_len == 0
    }

    /// 前 `prefix_utf16` 个单元写成的文本是否与摘要一致。
    pub fn matches_text(&self, text: &str, prefix_utf16: u32) -> bool {
        let length = prefix_utf16 as usize;
        if length == 0 || length > self.prefixes.len() {
            return false;
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        if units.len() != length {
            return false;
        }
        hash_units(&units) == self.prefixes[length - 1]
    }

    /// `text` 的末尾是否恰好是这段提交的前 `prefix_utf16` 个单元。
    pub fn matches_tail(&self, text: &str, prefix_utf16: u32) -> bool {
        let length = prefix_utf16 as usize;
        if length == 0 || length > self.prefixes.len() {
            return false;
        }
        let units: Vec<u16> = text.encode_utf16().collect();
        if units.len() < length {
            return false;
        }
        hash_units(&units[units.len() - length..]) == self.prefixes[length - 1]
    }
}

/// 一次提交所属的会话/实例/焦点/应用作用域身份。
///
/// `fingerprint` 是宿主 exe 名(或等价作用域标识)的单向哈希;
/// 原始名字只留在 `Engine::host`,不进入记忆层。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub struct CommitScope {
    pub session: u64,
    pub incarnation: u64,
    pub focus_epoch: u64,
    pub fingerprint: u64,
}

impl CommitScope {
    /// 用作用域标识生成身份;空标识与默认值一致。
    pub fn new(session: u64, incarnation: u64, focus_epoch: u64, scope: &str) -> Self {
        Self {
            session,
            incarnation,
            focus_epoch,
            fingerprint: if scope.is_empty() {
                0
            } else {
                hash_bytes(scope.as_bytes())
            },
        }
    }
}

/// 一次写回的最小归属信息。
///
/// 只含身份、长度与局部边界摘要;绝不携带完整宿主文档或左右文。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct CommitAnchor {
    pub commit_id: CommitId,
    pub composition_id: CompositionId,
    /// 组合内的提交序号(从 1 开始)。
    pub sequence: u64,
    pub scope: CommitScope,
    pub committed_utf16_len: u32,
    pub continuity_generation: u64,
    pub privacy_generation: u64,
    /// 写回显示文本的局部摘要。
    pub boundary: BoundarySummary,
    /// 规范字形(简繁转换前)的局部摘要;两者等长时用于交叉核对。
    pub canonical: BoundarySummary,
}

impl CommitAnchor {
    /// 组装一个锚点。`continuity_generation` 由链在接纳时改写。
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        commit_id: CommitId,
        composition_id: CompositionId,
        sequence: u64,
        scope: CommitScope,
        committed_text: &str,
        canonical_text: &str,
        continuity_generation: u64,
        privacy_generation: u64,
    ) -> Self {
        Self {
            commit_id,
            composition_id,
            sequence,
            scope,
            committed_utf16_len: committed_text.encode_utf16().count() as u32,
            continuity_generation,
            privacy_generation,
            boundary: BoundarySummary::of(committed_text),
            canonical: BoundarySummary::of(canonical_text),
        }
    }

    pub const fn session(&self) -> u64 {
        self.scope.session
    }

    pub const fn incarnation(&self) -> u64 {
        self.scope.incarnation
    }

    pub const fn focus_epoch(&self) -> u64 {
        self.scope.focus_epoch
    }

    /// 宿主末尾是否仍以这段提交的 `remaining_utf16` 前缀结尾。
    pub fn matches_tail(&self, text: &str, remaining_utf16: u32) -> bool {
        self.boundary.matches_tail(text, remaining_utf16)
            || self.canonical.matches_tail(text, remaining_utf16)
    }
}

/// 断链原因。只作诊断与测试观察,不影响输入本身。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum ChainBreak {
    FocusChanged,
    UnknownSelection,
    ExternalEdit,
    HostRewrite,
    PrivacyChanged,
    ScopeChanged,
    AckLost,
    OutOfOrder,
}

/// 链接纳一次提交的结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChainAdvance {
    /// 接纳后的连续代次。
    pub generation: u64,
    /// 本次接纳前发生过断链的原因;`None` 表示无缝续接。
    pub broke: Option<ChainBreak>,
}

/// 链上一次断链的原因。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ChainState {
    pub generation: u64,
    pub last_break: Option<ChainBreak>,
    pub anchors: usize,
}

#[derive(Clone, Debug)]
struct ChainLink {
    anchor: CommitAnchor,
    /// 删掉尾部后仍可验证的前缀长度(UTF-16)。
    remaining_utf16: u32,
}

/// 本 IME 连续提交锚点链。
#[derive(Clone, Debug)]
pub struct ContinuityChain {
    generation: u64,
    privacy_generation: u64,
    scope: Option<CommitScope>,
    links: VecDeque<ChainLink>,
    capacity: usize,
    last_break: Option<ChainBreak>,
}

impl ContinuityChain {
    /// 以当前隐私代次起链。
    pub fn new(privacy_generation: u64) -> Self {
        Self {
            generation: 0,
            privacy_generation,
            scope: None,
            links: VecDeque::new(),
            capacity: MAX_CHAIN_ANCHORS,
            last_break: None,
        }
    }

    pub const fn generation(&self) -> u64 {
        self.generation
    }

    pub const fn privacy_generation(&self) -> u64 {
        self.privacy_generation
    }

    pub fn len(&self) -> usize {
        self.links.len()
    }

    pub fn is_empty(&self) -> bool {
        self.links.is_empty()
    }

    /// 最近一个仍可验证的锚点。
    pub fn last(&self) -> Option<&CommitAnchor> {
        self.links.back().map(|link| &link.anchor)
    }

    /// 链上仍可验证的完整前缀长度。
    pub fn remaining_utf16(&self) -> Option<u32> {
        self.links.back().map(|link| link.remaining_utf16)
    }

    pub fn state(&self) -> ChainState {
        ChainState {
            generation: self.generation,
            last_break: self.last_break,
            anchors: self.links.len(),
        }
    }

    /// 主动断链:递增代次,丢弃全部锚点。返回新代次。
    pub fn break_chain(&mut self, reason: ChainBreak) -> u64 {
        self.generation = self.generation.saturating_add(1);
        self.links.clear();
        self.scope = None;
        self.last_break = Some(reason);
        self.generation
    }

    /// 隐私代次变化:断链并记住新代次。返回是否真的断链。
    pub fn observe_privacy(&mut self, privacy_generation: u64) -> bool {
        if self.privacy_generation == privacy_generation {
            return false;
        }
        self.privacy_generation = privacy_generation;
        self.break_chain(ChainBreak::PrivacyChanged);
        true
    }

    /// 作用域变化(宿主/应用切换):断链。
    pub fn observe_scope(&mut self, scope: CommitScope) -> bool {
        if self.scope.is_some_and(|current| current != scope) {
            self.break_chain(ChainBreak::ScopeChanged);
            return true;
        }
        false
    }

    /// 接纳一次提交锚点。
    ///
    /// 隐私/作用域不一致、组合序号不连续(ACK 丢失或乱序)时先断链,
    /// 再把这次提交作为新代次的第一个锚点接纳;不会吞掉这次提交,
    /// 也不会把旧片段与新片段拼成同一条可学习链。
    pub fn accept(&mut self, mut anchor: CommitAnchor) -> ChainAdvance {
        if self
            .links
            .iter()
            .any(|link| link.anchor.commit_id == anchor.commit_id)
        {
            return ChainAdvance {
                generation: self.generation,
                broke: None,
            };
        }
        let mut broke = None;
        if anchor.privacy_generation != self.privacy_generation {
            broke = Some(ChainBreak::PrivacyChanged);
        } else if self.scope.is_some_and(|scope| scope != anchor.scope) {
            broke = Some(ChainBreak::ScopeChanged);
        } else if let Some(last) = self.links.back().map(|link| &link.anchor) {
            let expected = if last.composition_id == anchor.composition_id {
                last.sequence.saturating_add(1)
            } else {
                1
            };
            if anchor.sequence != expected {
                broke = Some(ChainBreak::OutOfOrder);
            }
        }
        if let Some(reason) = broke {
            self.break_chain(reason);
            // 代次只进不退:迟到的旧代次锚点不能把链的隐私代次拨回去。
            self.privacy_generation = self.privacy_generation.max(anchor.privacy_generation);
        }
        self.scope = Some(anchor.scope);
        anchor.continuity_generation = self.generation;
        self.links.push_back(ChainLink {
            remaining_utf16: anchor.committed_utf16_len,
            anchor,
        });
        while self.links.len() > self.capacity {
            self.links.pop_front();
        }
        ChainAdvance {
            generation: self.generation,
            broke,
        }
    }

    /// 宿主正文末尾仍能验证到链尾时返回 `true`;否则断链并返回 `false`。
    ///
    /// 新锚点尚未写进宿主读回窗口时由调用方先更新本地上下文,避免把
    /// 正常的分段上屏误判成外部编辑。
    pub fn verify_tail(&mut self, text: &str) -> bool {
        let Some(link) = self.links.back() else {
            return true;
        };
        if link.anchor.matches_tail(text, link.remaining_utf16) {
            return true;
        }
        self.break_chain(ChainBreak::ExternalEdit);
        false
    }

    /// 丢弃一个已撤回提交的锚点;链上其余片段的相对顺序不变。
    pub fn forget(&mut self, commit_id: CommitId) {
        self.links.retain(|link| link.anchor.commit_id != commit_id);
        if self.links.is_empty() {
            self.scope = None;
        }
    }

    /// 只计算、不改链的一次删除判定。
    pub fn plan_deletion(&self, deleted_utf16: u32) -> Deletion {
        if deleted_utf16 == 0 || self.links.is_empty() {
            return Deletion::Unknown;
        }
        let mut left = deleted_utf16;
        let mut complete = Vec::new();
        let mut partial = None;
        for link in self.links.iter().rev() {
            if left >= link.remaining_utf16 {
                left -= link.remaining_utf16;
                complete.push(link.anchor.commit_id);
                if left == 0 {
                    break;
                }
            } else {
                partial = Some(PartialDeletion {
                    commit_id: link.anchor.commit_id,
                    remaining_utf16: link.remaining_utf16 - left,
                });
                left = 0;
                break;
            }
        }
        let attributed = deleted_utf16.saturating_sub(left);
        Deletion::Plan(DeletionPlan {
            complete,
            partial,
            external: left > 0,
            attributed_utf16: attributed,
        })
    }

    /// 判定并推进链:完全删除的锚点被移除,部分删除的锚点缩短到剩余前缀。
    pub fn apply_deletion(&mut self, deleted_utf16: u32) -> Deletion {
        let Deletion::Plan(plan) = self.plan_deletion(deleted_utf16) else {
            return Deletion::Unknown;
        };
        for commit_id in &plan.complete {
            if self
                .links
                .back()
                .is_some_and(|link| link.anchor.commit_id == *commit_id)
            {
                self.links.pop_back();
            }
        }
        if let Some(partial) = plan.partial
            && let Some(link) = self.links.back_mut()
            && link.anchor.commit_id == partial.commit_id
        {
            link.remaining_utf16 = partial.remaining_utf16;
        }
        if plan.external {
            // 删除范围越过本 IME 已知片段:外部内容也被删掉了,
            // 后续归属不可证,断链且不产生任何负反馈。
            self.break_chain(ChainBreak::ExternalEdit);
        }
        Deletion::Plan(plan)
    }
}

/// 部分删除后仍可验证的前缀。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct PartialDeletion {
    pub commit_id: CommitId,
    pub remaining_utf16: u32,
}

/// 一次退格/删除的归属判定。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct DeletionPlan {
    /// 被完整删除的提交,按从新到旧排列。
    pub complete: Vec<CommitId>,
    /// 只删掉尾部、仍保留前缀的提交。
    pub partial: Option<PartialDeletion>,
    /// 删除范围超出链上已知片段(外部内容也被删掉)。
    pub external: bool,
    /// 归属于本 IME 片段的删除长度。
    pub attributed_utf16: u32,
}

/// 删除判定。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Deletion {
    /// 没有锚点或没有删除:无法判断是否删了本 IME 内容。
    Unknown,
    Plan(DeletionPlan),
}

/// 派生贡献的类别与反向索引所需的全部信息。
///
/// 只含学习键、词面、动作 id 与少量整数;不包含宿主正文。
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum Contribution {
    /// 词记忆(独立选词或分段选词)。`sentence` 表示整句自动造词。
    Word {
        key: String,
        word: String,
        fragment: bool,
        sentence: bool,
    },
    /// 原样击键串记忆。
    Raw {
        typed: String,
        word: String,
        sentence: bool,
    },
    /// 纠正证据。
    Correction { key: String, word: String },
    /// 跳过其他候选产生的负反馈。`restore_*` 记录执行前该词是否真的有
    /// 可减的使用/纠正证据;撤回时只还原确实被减掉的部分,避免凭空加分。
    Skip {
        key: String,
        word: String,
        restore_uses: bool,
        restore_correction: bool,
    },
    /// 误选负反馈;`prior_miss` 是执行前已有的误选记号,撤回时原样还原。
    Mispick {
        key: String,
        word: String,
        restore_uses: bool,
        restore_correction: bool,
        prior_miss: Option<u64>,
    },
    /// 模糊组习惯。
    Groups { mask: u8 },
    /// 相邻词序(跨词转移)。
    Transition {
        previous: Option<String>,
        words: Vec<String>,
    },
    /// 近期选择。
    RecentPick {
        scheme: String,
        typed: String,
        word: String,
        sentence: bool,
    },
    /// 个人英文词。
    English { word: String },
    /// 快捷词的字面原文次数。
    Literal { key: String, action: String },
    /// 神经缓存的对应事件;可选,由 Server 绑定。
    Neural { event_id: u64 },
}

impl Contribution {
    /// 部分删除只撤销整句、跨词词序与组合模板级贡献;
    /// 完整片段自身的词记忆仍可证实,必须保留。
    pub fn is_sentence_level(&self) -> bool {
        match self {
            Self::Word { sentence, .. }
            | Self::Raw { sentence, .. }
            | Self::RecentPick { sentence, .. } => *sentence,
            Self::Transition { .. } => true,
            _ => false,
        }
    }

    pub fn neural_event(&self) -> Option<u64> {
        match self {
            Self::Neural { event_id } => Some(*event_id),
            _ => None,
        }
    }
}

/// 撤回范围。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WithdrawScope {
    /// 完整删除:撤销全部派生贡献。
    Full,
    /// 部分删除:只撤销受影响的整句/词序/组合模板贡献。
    Partial,
}

/// 撤回结果。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WithdrawOutcome {
    /// 已完整撤回(本次真正删除了记录)。
    Revoked,
    /// 已部分撤回;其余贡献仍留在账本里。
    PartiallyRevoked,
    /// 之前已经完整撤回;幂等,不二次扣分。
    AlreadyRevoked,
    /// 从未登记、或已超过精确窗口:不报错,也不改任何学习状态。
    #[default]
    Unknown,
}

/// 一次撤回需要反向执行的贡献。
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct WithdrawReport {
    pub outcome: WithdrawOutcome,
    /// 调用方按这些条目反向撤销学习结果。
    pub contributions: Vec<Contribution>,
    /// 需要同步撤回的神经缓存事件号。
    pub neural_events: Vec<u64>,
    /// 撤回请求来自旧代次(不算错误,只作诊断)。
    pub stale_generation: bool,
}

impl WithdrawReport {
    pub fn is_revoked(&self) -> bool {
        matches!(
            self.outcome,
            WithdrawOutcome::Revoked | WithdrawOutcome::PartiallyRevoked
        )
    }
}

#[derive(Clone, Debug)]
struct CommitRecord {
    generation: u64,
    privacy_generation: u64,
    recorded_at: u64,
    contributions: Vec<Contribution>,
}

/// 派生贡献账本与反向索引。
///
/// 按 [`CommitId`] 记录全部派生贡献,支持完整/部分撤回与有界保留。
/// 记录只含学习键与词面(和词库本身同样敏感),随精确窗口淘汰。
#[derive(Clone, Debug)]
pub struct ProvenanceLedger {
    records: BTreeMap<CommitId, CommitRecord>,
    /// 神经事件号 → 提交身份的反向索引。
    neural_index: BTreeMap<u64, CommitId>,
    tombstones: BTreeSet<CommitId>,
    tombstone_order: VecDeque<CommitId>,
    max_records: usize,
    max_tombstones: usize,
    retention_secs: u64,
}

impl Default for ProvenanceLedger {
    fn default() -> Self {
        Self {
            records: BTreeMap::new(),
            neural_index: BTreeMap::new(),
            tombstones: BTreeSet::new(),
            tombstone_order: VecDeque::new(),
            max_records: MAX_PROVENANCE_RECORDS,
            max_tombstones: MAX_TOMBSTONES,
            retention_secs: PROVENANCE_RETENTION_SECS,
        }
    }
}

impl ProvenanceLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// 精确撤回窗口(秒)。
    pub const fn retention_secs(&self) -> u64 {
        self.retention_secs
    }

    /// 账本里的提交数。
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    pub fn contains(&self, commit_id: CommitId) -> bool {
        self.records.contains_key(&commit_id)
    }

    /// 一次提交当前登记的贡献;已撤回或已淘汰时为 `None`。
    pub fn contributions(&self, commit_id: CommitId) -> Option<&[Contribution]> {
        self.records
            .get(&commit_id)
            .map(|record| record.contributions.as_slice())
    }

    /// 登记这次提交时的隐私代次(诊断用,不含正文)。
    pub fn commit_privacy_generation(&self, commit_id: CommitId) -> Option<u64> {
        self.records
            .get(&commit_id)
            .map(|record| record.privacy_generation)
    }

    /// 登记一次已生效提交的全部派生贡献。重复登记不覆盖原记录。
    pub fn record(
        &mut self,
        commit_id: CommitId,
        generation: u64,
        privacy_generation: u64,
        recorded_at: u64,
        contributions: Vec<Contribution>,
    ) -> bool {
        if self.tombstones.contains(&commit_id) || self.records.contains_key(&commit_id) {
            return false;
        }
        self.prune(recorded_at);
        self.records.insert(
            commit_id,
            CommitRecord {
                generation,
                privacy_generation,
                recorded_at,
                contributions,
            },
        );
        while self.records.len() > self.max_records {
            let Some(oldest) = self.records.keys().next().copied() else {
                break;
            };
            self.records.remove(&oldest);
        }
        true
    }

    /// 把神经缓存事件号绑到一次已登记的提交上。已撤回/已淘汰时返回 `false`。
    pub fn bind_neural(&mut self, commit_id: CommitId, event_id: u64) -> bool {
        let Some(record) = self.records.get_mut(&commit_id) else {
            return false;
        };
        if record
            .contributions
            .iter()
            .any(|contribution| contribution.neural_event() == Some(event_id))
        {
            return true;
        }
        record.contributions.push(Contribution::Neural { event_id });
        self.neural_index.insert(event_id, commit_id);
        true
    }

    /// 神经事件号对应的提交身份(反向索引)。
    pub fn commit_for_neural(&self, event_id: u64) -> Option<CommitId> {
        self.neural_index.get(&event_id).copied()
    }

    /// 按提交撤回。
    ///
    /// `scope = Full` 完整删除记录并留下有界墓碑;`scope = Partial` 只摘掉
    /// 整句/词序/组合模板条目,记录继续保留,供之后的完整删除继续撤回。
    /// 重复调用、未知身份、旧代次请求都返回安全结果,不二次扣分。
    pub fn withdraw(
        &mut self,
        commit_id: CommitId,
        _cause: WithdrawCause,
        now: u64,
        current_generation: u64,
        scope: WithdrawScope,
    ) -> WithdrawReport {
        self.prune(now);
        if self.tombstones.contains(&commit_id) {
            return WithdrawReport {
                outcome: WithdrawOutcome::AlreadyRevoked,
                ..WithdrawReport::default()
            };
        }
        let Some(record) = self.records.get(&commit_id) else {
            return WithdrawReport::default();
        };
        let stale_generation = record.generation != current_generation;
        match scope {
            WithdrawScope::Full => {
                let record = self.records.remove(&commit_id).expect("刚查到的记录");
                self.remember_tombstone(commit_id);
                for contribution in &record.contributions {
                    if let Some(event_id) = contribution.neural_event() {
                        self.neural_index.remove(&event_id);
                    }
                }
                let (neural_events, contributions): (Vec<_>, Vec<_>) = record
                    .contributions
                    .into_iter()
                    .partition(|contribution| contribution.neural_event().is_some());
                WithdrawReport {
                    outcome: WithdrawOutcome::Revoked,
                    contributions,
                    neural_events: neural_events
                        .into_iter()
                        .filter_map(|contribution| contribution.neural_event())
                        .collect(),
                    stale_generation,
                }
            }
            WithdrawScope::Partial => {
                let revoked = {
                    let record = self.records.get_mut(&commit_id).expect("刚查到的记录");
                    let mut keep = Vec::with_capacity(record.contributions.len());
                    let mut revoked = Vec::new();
                    for contribution in record.contributions.drain(..) {
                        if contribution.is_sentence_level() {
                            revoked.push(contribution);
                        } else {
                            keep.push(contribution);
                        }
                    }
                    record.contributions = keep;
                    revoked
                };
                self.prune(now);
                let (neural_events, contributions): (Vec<_>, Vec<_>) = revoked
                    .into_iter()
                    .partition(|contribution| contribution.neural_event().is_some());
                WithdrawReport {
                    outcome: WithdrawOutcome::PartiallyRevoked,
                    contributions,
                    neural_events: neural_events
                        .into_iter()
                        .filter_map(|contribution| contribution.neural_event())
                        .collect(),
                    stale_generation,
                }
            }
        }
    }

    /// 淘汰超过精确窗口或超出上限的记录。被淘汰的提交之后撤回会得到
    /// `Unknown`,不会再改动任何学习状态。
    pub fn prune(&mut self, now: u64) {
        let cutoff = now.saturating_sub(self.retention_secs);
        while self.records.len() > self.max_records
            || self
                .records
                .values()
                .next()
                .is_some_and(|record| record.recorded_at <= cutoff)
        {
            let Some(oldest) = self.records.keys().next().copied() else {
                break;
            };
            if let Some(record) = self.records.remove(&oldest) {
                for contribution in &record.contributions {
                    if let Some(event_id) = contribution.neural_event() {
                        self.neural_index.remove(&event_id);
                    }
                }
            }
        }
    }

    fn remember_tombstone(&mut self, commit_id: CommitId) {
        if self.tombstones.insert(commit_id) {
            self.tombstone_order.push_back(commit_id);
        }
        while self.tombstone_order.len() > self.max_tombstones {
            if let Some(oldest) = self.tombstone_order.pop_front() {
                self.tombstones.remove(&oldest);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::IdentitySource;

    const NOW: u64 = 1_000;
    const GENERATION: u64 = 0;

    fn scope(host: &str) -> CommitScope {
        CommitScope::new(7, 3, 1, host)
    }

    fn anchor(
        ids: &mut IdentitySource,
        composition: CompositionId,
        sequence: u64,
        text: &str,
    ) -> CommitAnchor {
        CommitAnchor::new(
            ids.next_commit(),
            composition,
            sequence,
            scope("host.exe"),
            text,
            text,
            0,
            GENERATION,
        )
    }

    fn word(key: &str, word: &str, sentence: bool) -> Contribution {
        Contribution::Word {
            key: key.into(),
            word: word.into(),
            fragment: false,
            sentence,
        }
    }

    #[test]
    fn boundary_summary_verifies_tail_and_prefix_without_storing_text() {
        let summary = BoundarySummary::of("你好世界");
        assert_eq!(summary.utf16_len(), 4);
        assert!(summary.matches_tail("这是你好世界", 4));
        assert!(summary.matches_tail("这是你好", 2));
        assert!(!summary.matches_tail("这是你好世", 4));
        assert!(summary.matches_text("你好", 2));
        assert!(!summary.matches_text("你好世界!", 4));
        assert!(!summary.matches_tail("你好", 4));
        assert!(BoundarySummary::default().is_empty());
    }

    #[test]
    fn chain_accepts_continuous_commits_and_breaks_on_gaps() {
        let mut ids = IdentitySource::with_instance(11);
        let composition = ids.next_composition();
        let mut chain = ContinuityChain::new(GENERATION);
        let first = anchor(&mut ids, composition, 1, "你");
        let advance = chain.accept(first.clone());
        assert_eq!(advance.generation, 0);
        assert_eq!(advance.broke, None);
        assert_eq!(chain.last().map(|a| a.commit_id), Some(first.commit_id));

        let second = anchor(&mut ids, composition, 2, "好");
        assert_eq!(chain.accept(second.clone()).broke, None);
        assert_eq!(chain.len(), 2);

        // ACK 丢失导致序号跳跃:断链,但新提交仍被接纳。
        let skipped = anchor(&mut ids, composition, 5, "世界");
        let advance = chain.accept(skipped.clone());
        assert_eq!(advance.broke, Some(ChainBreak::OutOfOrder));
        assert_eq!(advance.generation, 1);
        assert_eq!(chain.len(), 1);
        assert_eq!(chain.state().last_break, Some(ChainBreak::OutOfOrder));
        assert_eq!(chain.last().unwrap().continuity_generation, 1);
    }

    #[test]
    fn chain_breaks_on_scope_privacy_and_host_edits_but_keeps_accepting() {
        let mut ids = IdentitySource::with_instance(12);
        let composition = ids.next_composition();
        let mut chain = ContinuityChain::new(GENERATION);
        let first = anchor(&mut ids, composition, 1, "你好");
        chain.accept(first);

        let mut other = anchor(&mut ids, composition, 1, "世界");
        other.scope = scope("other.exe");
        let advance = chain.accept(other);
        assert_eq!(advance.broke, Some(ChainBreak::ScopeChanged));
        assert_eq!(chain.len(), 1, "断链后新片段仍是新代次的锚点");

        assert!(!chain.verify_tail("外部正文"));
        assert_eq!(chain.state().last_break, Some(ChainBreak::ExternalEdit));
        assert!(chain.is_empty());

        chain.accept(anchor(&mut ids, composition, 1, "你"));
        assert!(chain.observe_privacy(1));
        assert!(chain.is_empty());
        assert_eq!(chain.privacy_generation(), 1);
    }

    #[test]
    fn deletion_plan_distinguishes_complete_partial_and_external_ranges() {
        let mut ids = IdentitySource::with_instance(13);
        let composition = ids.next_composition();
        let mut chain = ContinuityChain::new(GENERATION);
        let first = anchor(&mut ids, composition, 1, "你好");
        let second = anchor(&mut ids, composition, 2, "世界");
        chain.accept(first.clone());
        chain.accept(second.clone());

        let Deletion::Plan(plan) = chain.plan_deletion(1) else {
            panic!("应能判定部分删除");
        };
        assert_eq!(plan.partial.unwrap().commit_id, second.commit_id);
        assert_eq!(plan.partial.unwrap().remaining_utf16, 1);
        assert!(plan.complete.is_empty());
        assert!(!plan.external);

        let Deletion::Plan(plan) = chain.plan_deletion(3) else {
            panic!("应能判定跨片段删除");
        };
        assert_eq!(plan.complete, vec![second.commit_id]);
        assert_eq!(plan.partial.unwrap().commit_id, first.commit_id);
        assert_eq!(plan.partial.unwrap().remaining_utf16, 1);
        assert_eq!(plan.attributed_utf16, 3);

        let Deletion::Plan(plan) = chain.apply_deletion(2) else {
            panic!("应能判定完全删除");
        };
        assert_eq!(plan.complete, vec![second.commit_id]);
        assert_eq!(chain.remaining_utf16(), Some(2));
        assert_eq!(chain.len(), 1, "只剩仍可验证的完整片段");

        let Deletion::Plan(plan) = chain.apply_deletion(4) else {
            panic!("删除范围越过链上片段");
        };
        assert!(plan.external);
        assert!(chain.is_empty(), "外部删除后断链");
        assert_eq!(chain.state().last_break, Some(ChainBreak::ExternalEdit));
        assert_eq!(chain.apply_deletion(1), Deletion::Unknown);
    }

    #[test]
    fn ledger_records_withdraws_and_is_idempotent() {
        let mut ids = IdentitySource::with_instance(14);
        let mut ledger = ProvenanceLedger::new();
        let id = ids.next_commit();
        assert!(ledger.record(
            id,
            0,
            GENERATION,
            NOW,
            vec![
                word("ni", "你", false),
                Contribution::Skip {
                    key: "ni".into(),
                    word: "尼".into(),
                    restore_uses: true,
                    restore_correction: true,
                },
                Contribution::Transition {
                    previous: Some("你".into()),
                    words: vec!["好".into()],
                },
                Contribution::Neural { event_id: 9 },
            ],
        ));
        assert!(
            !ledger.record(id, 0, GENERATION, NOW, vec![]),
            "重复登记不覆盖"
        );
        assert_eq!(ledger.len(), 1);
        assert_eq!(ledger.commit_privacy_generation(id), Some(GENERATION));
        assert!(ledger.bind_neural(id, 10));
        assert_eq!(ledger.commit_for_neural(10), Some(id));

        let report = ledger.withdraw(id, WithdrawCause::HostUndo, NOW + 1, 0, WithdrawScope::Full);
        assert_eq!(report.outcome, WithdrawOutcome::Revoked);
        assert_eq!(report.neural_events.len(), 2);
        assert_eq!(report.contributions.len(), 3);
        assert!(ledger.is_empty());
        assert_eq!(ledger.commit_for_neural(9), None, "反向索引随撤回清空");
        assert_eq!(ledger.commit_for_neural(10), None);

        for _ in 0..3 {
            let repeated =
                ledger.withdraw(id, WithdrawCause::HostUndo, NOW + 2, 0, WithdrawScope::Full);
            assert_eq!(repeated.outcome, WithdrawOutcome::AlreadyRevoked);
            assert!(repeated.contributions.is_empty());
        }
        let unknown = ledger.withdraw(
            ids.next_commit(),
            WithdrawCause::HostUndo,
            NOW,
            0,
            WithdrawScope::Full,
        );
        assert_eq!(unknown.outcome, WithdrawOutcome::Unknown);
        assert!(
            !ledger.record(id, 0, GENERATION, NOW, vec![]),
            "墓碑阻止复活"
        );
    }

    #[test]
    fn partial_withdrawal_keeps_complete_fragment_contributions() {
        let mut ids = IdentitySource::with_instance(15);
        let mut ledger = ProvenanceLedger::new();
        let id = ids.next_commit();
        ledger.record(
            id,
            4,
            GENERATION,
            NOW,
            vec![
                word("ni'hao", "你好", false),
                word("ni'hao'", "你好世界", true),
                Contribution::Raw {
                    typed: "nihao".into(),
                    word: "你好".into(),
                    sentence: false,
                },
                Contribution::Transition {
                    previous: Some("你".into()),
                    words: vec!["好".into()],
                },
                Contribution::RecentPick {
                    scheme: "full".into(),
                    typed: "ni'hao".into(),
                    word: "你好世界".into(),
                    sentence: true,
                },
            ],
        );
        let report = ledger.withdraw(
            id,
            WithdrawCause::PartialDelete,
            NOW + 2,
            9,
            WithdrawScope::Partial,
        );
        assert_eq!(report.outcome, WithdrawOutcome::PartiallyRevoked);
        assert!(report.stale_generation, "旧代次撤回只标记,不报错");
        assert_eq!(
            report.contributions.len(),
            3,
            "整句/词序/整句近期选择被撤销"
        );
        assert!(
            report
                .contributions
                .iter()
                .all(Contribution::is_sentence_level)
        );
        let kept = ledger.contributions(id).expect("记录仍保留");
        assert_eq!(kept.len(), 2);
        assert!(kept.iter().all(|entry| !entry.is_sentence_level()));

        let again = ledger.withdraw(
            id,
            WithdrawCause::PartialDelete,
            NOW + 3,
            9,
            WithdrawScope::Partial,
        );
        assert_eq!(again.outcome, WithdrawOutcome::PartiallyRevoked);
        assert!(again.contributions.is_empty(), "重复部分撤回不二次扣分");

        let full = ledger.withdraw(id, WithdrawCause::HostUndo, NOW + 4, 9, WithdrawScope::Full);
        assert_eq!(full.outcome, WithdrawOutcome::Revoked);
        assert_eq!(full.contributions.len(), 2, "完整删除再撤销保留的片段贡献");
    }

    #[test]
    fn pruned_records_report_unknown_without_double_feedback() {
        let mut ids = IdentitySource::with_instance(16);
        let mut ledger = ProvenanceLedger::new();
        let id = ids.next_commit();
        ledger.record(id, 0, GENERATION, NOW, vec![word("ni", "你", false)]);
        ledger.prune(NOW + PROVENANCE_RETENTION_SECS + 1);
        assert!(ledger.is_empty());
        let report = ledger.withdraw(
            id,
            WithdrawCause::HostUndo,
            NOW + 100,
            0,
            WithdrawScope::Full,
        );
        assert_eq!(report.outcome, WithdrawOutcome::Unknown);
        assert!(report.contributions.is_empty());
    }

    #[test]
    fn ledger_capacity_is_bounded() {
        let mut ids = IdentitySource::with_instance(17);
        let mut ledger = ProvenanceLedger::new();
        ledger.max_records = 4;
        for _ in 0..10 {
            let id = ids.next_commit();
            assert!(ledger.record(id, 0, GENERATION, NOW, vec![word("ni", "你", false)]));
        }
        assert_eq!(ledger.len(), 4);
    }
}
