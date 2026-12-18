//! 提交意图与学习增量。
//!
//! 每次上屏先构造一份 [`CommitIntent`]:身份、发布版本、规范词面与这次提交
//! 准备执行的全部学习动作。学习动作不再直接写 [`UserDict`],而是先收进
//! [`LearningDelta`],由提交事务决定何时生效:
//!
//! * [`CommitExecutionMode::Immediate`](crate::CommitExecutionMode::Immediate)
//!   是默认兼容模式:登记事务后立刻确认并执行,与旧行为逐条等价。
//! * [`CommitExecutionMode::DeferredAck`](crate::CommitExecutionMode::DeferredAck)
//!   只登记 [`CommitIntent`];宿主确认(`Engine::acknowledge_commit`)之前共享
//!   用户词库的修订号与内容都保持不变。
//!
//! 增量里只保存学习键、规范词面、派生的两字左邻作用域与近期选择快照;
//! 完整宿主左文/右文绝不进入 `CommitIntent`,也不进入任何可持久化事件。

use lueying_memory::event::{
    CommitId, CommitState, CompositionId, DiscardReason, IntentProof, PublicationRevision,
    WithdrawCause, WriteProof,
};
use lueying_memory::provenance::{Contribution, WithdrawScope};
use lueying_memory::transaction::{CommitSpec, CommitTransition};
use lueying_ranking::{CandidateId, LearnPolicy, PoolRevision};

use crate::Engine;
use crate::user::{RecentPick, UserDict};

/// 待确认提交的有效期。
///
/// 规格 2.7 已冻结「60 秒」作为首版误选关联与精确确认窗口;这里沿用同一窗口
/// (`MISPICK_SECS`),不新增调参。过期提交在 `acknowledge` 时直接丢弃。
pub(crate) const PENDING_COMMIT_TTL_SECS: u64 = crate::user::MISPICK_SECS;

/// 学习动作在什么时机生效,以及自动证据落在哪一层。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum CommitExecutionMode {
    /// 默认兼容模式:提交即确认、即学习,不等宿主写回证明。
    #[default]
    Immediate,
    /// 事务确认模式:只有 `acknowledge_commit` 成功后才应用学习增量。
    DeferredAck,
    /// 生产模式:延迟到宿主写回证明之后学习,并**按来源分层**。
    ///
    /// 用户显式动作(点选、回车、英文确认)进入显式手工词库;
    /// 引擎自动落定/默认首选/分段造词只作为可撤销的自动证据进入内存投影,
    /// 由 [`EntrySource::Auto`] 标记,永不出现在明文导出里。
    /// 与 [`Self::DeferredAck`] 的区别只在这里:时机相同,来源不同。
    DeferredAckExplicitOnly,
}

/// 学习证据的来源。
///
/// 明文导出边界(`user.tsv`)只允许 [`Self::Manual`]:自动证据与来源不明的
/// 旧档案一律被 [`crate::UserDict::export`] 硬过滤,即使外层调用导出也拿不到
/// 一个字节的自动学习记录。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd, Hash)]
pub enum EntrySource {
    /// 用户显式维护/显式确认的词条。
    #[default]
    Manual,
    /// 引擎自动确认的弱证据:只在内存投影里生效,可撤销、不导出。
    Auto,
    /// 来源不明的旧档案:只读隔离,等用户显式迁移。
    Legacy,
}

impl EntrySource {
    /// 是否允许出现在明文导出里。只有显式手工来源可以。
    pub const fn is_exportable(self) -> bool {
        matches!(self, Self::Manual)
    }

    /// 诊断用固定文本;不含任何正文。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::Auto => "auto",
            Self::Legacy => "legacy",
        }
    }
}

/// 一条可延迟执行的学习动作。
///
/// 顺序就是旧 `user_learn` 调用的顺序;`apply_learning_delta` 严格按序执行。
/// 左邻作用域是提交时从上下文提取的两字/三态值,不是完整宿主正文。
#[derive(Clone, Debug, PartialEq)]
pub enum LearningAction {
    /// 普通词学习(独立选词)。
    Learn { key: String, word: String },
    /// 分段选词:只在见过的两字左邻下回放读音词加分。
    LearnFragment {
        key: String,
        word: String,
        scope: Option<[char; 2]>,
    },
    /// 用户明确确认的英文词。
    LearnEnglish { word: String },
    /// 快捷触发词下选了字面原文,记录一次同键习惯。
    LearnLiteral { key: String, action: String },
    /// 同键下越过的候选:负反馈。
    Skip { key: String, word: String },
    /// 上一次选择被立刻改选:误选。
    Mispick { key: String, word: String },
    /// 非首选位置被主动选中:纠正证据。
    Correction { key: String, word: String },
    /// 模糊组读法习惯;`None` 表示左邻无从判断,`Some(None)` 是句首。
    LearnGroups {
        mask: u8,
        scope: Option<Option<[char; 2]>>,
    },
    /// 相邻词序。
    LearnTransitions {
        previous: Option<String>,
        words: Vec<String>,
    },
    /// 原样击键串记忆,同样只带派生作用域。
    LearnRaw {
        typed: String,
        word: String,
        scope: Option<[char; 2]>,
    },
    /// 近期选择快照;`at` 保持提交时刻,不随后续确认时间漂移。
    RememberPick {
        scheme: &'static str,
        pick: RecentPickRecord,
    },
}

/// 近期选择的持久化无关快照。
///
/// 与内部 `RecentPick` 字段一致;单独定义是为了让公开的 [`LearningDelta`]
/// 不依赖 `pub(crate)` 内部类型。
#[derive(Clone, Debug, PartialEq)]
pub struct RecentPickRecord {
    pub typed: String,
    pub word: String,
    pub display: String,
    pub key: String,
    pub spans: Vec<(usize, usize)>,
    pub exact: bool,
    pub trusted: bool,
    pub at: u64,
}

impl RecentPickRecord {
    pub(crate) fn to_pick(&self) -> RecentPick {
        RecentPick {
            word: self.word.clone(),
            display: self.display.clone(),
            key: self.key.clone(),
            spans: self.spans.clone(),
            exact: self.exact,
            trusted: self.trusted,
            at: self.at,
        }
    }
}

/// 一次提交准备执行的全部学习动作。
///
/// `sentence` 记住哪些动作属于整句/组合模板级贡献(自动造词的整句词条、
/// 整串原样记忆与整句近期选择)。贡献账本据此在部分删除时只撤销这些条目,
/// 保留仍可证实的完整片段。
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LearningDelta {
    actions: Vec<LearningAction>,
    sentence: Vec<usize>,
}

impl LearningDelta {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn push(&mut self, action: LearningAction) {
        self.actions.push(action);
    }

    /// 追加一条整句/组合模板级动作。
    pub fn push_sentence(&mut self, action: LearningAction) {
        self.sentence.push(self.actions.len());
        self.actions.push(action);
    }

    pub fn extend(&mut self, actions: impl IntoIterator<Item = LearningAction>) {
        self.actions.extend(actions);
    }

    pub fn actions(&self) -> &[LearningAction] {
        &self.actions
    }

    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    pub fn len(&self) -> usize {
        self.actions.len()
    }

    /// 是否属于整句/组合模板级动作。
    pub fn is_sentence_action(&self, index: usize) -> bool {
        self.sentence.binary_search(&index).is_ok()
    }

    /// 转成贡献账本条目。逐条对应 [`apply_learning_delta`],不改变执行路径。
    pub fn contributions(&self) -> Vec<Contribution> {
        self.actions
            .iter()
            .enumerate()
            .map(|(index, action)| {
                let sentence = self.sentence.contains(&index);
                match action {
                    LearningAction::Learn { key, word } => Contribution::Word {
                        key: key.clone(),
                        word: word.clone(),
                        fragment: false,
                        sentence,
                    },
                    LearningAction::LearnFragment { key, word, .. } => Contribution::Word {
                        key: key.clone(),
                        word: word.clone(),
                        fragment: true,
                        sentence,
                    },
                    LearningAction::LearnEnglish { word } => {
                        Contribution::English { word: word.clone() }
                    }
                    LearningAction::LearnLiteral { key, action } => Contribution::Literal {
                        key: key.clone(),
                        action: action.clone(),
                    },
                    LearningAction::Skip { key, word } => Contribution::Skip {
                        key: key.clone(),
                        word: word.clone(),
                        restore_uses: true,
                        restore_correction: true,
                    },
                    LearningAction::Mispick { key, word } => Contribution::Mispick {
                        key: key.clone(),
                        word: word.clone(),
                        restore_uses: true,
                        restore_correction: true,
                        prior_miss: None,
                    },
                    LearningAction::Correction { key, word } => Contribution::Correction {
                        key: key.clone(),
                        word: word.clone(),
                    },
                    LearningAction::LearnGroups { mask, .. } => {
                        Contribution::Groups { mask: *mask }
                    }
                    LearningAction::LearnTransitions { previous, words } => {
                        Contribution::Transition {
                            previous: previous.clone(),
                            words: words.clone(),
                        }
                    }
                    LearningAction::LearnRaw { typed, word, .. } => Contribution::Raw {
                        typed: typed.clone(),
                        word: word.clone(),
                        sentence,
                    },
                    LearningAction::RememberPick { scheme, pick } => Contribution::RecentPick {
                        scheme: (*scheme).to_string(),
                        typed: pick.typed.clone(),
                        word: pick.word.clone(),
                        sentence,
                    },
                }
            })
            .collect()
    }
}

/// 一次提交的只读摘要:宿主与神经缓存据此绑定短期记忆事件。
///
/// 每个字段都来自**引擎真正执行的提交**,不是调用方对按键的猜测:规范词面、
/// 学习键、选择位置、明确性、权重与提交前左文都由 Core 一次性产出。
/// `committed_text` 是真正写入文档的显示文本(简繁转换之后),用来核对上屏
/// 事件;`canonical_text` 是学习与记忆用的字形。
#[derive(Clone, Debug, PartialEq)]
pub struct CommitSummary {
    /// 本次提交的身份。
    pub commit_id: CommitId,
    /// 规范词面。
    pub canonical_text: String,
    /// 真正写入文档的显示文本。
    pub committed_text: String,
    /// 学习键(用户实际敲下的前缀,小写);可供神经缓存按输入查回。
    pub learning_key: Option<String>,
    /// 被选中候选在发布名单里的位置。
    pub selected_index: usize,
    /// 是否是用户明确选中(空格首选与自动落定都是隐含)。
    pub explicit: bool,
    /// 提交前的左邻上下文(不含本次上屏片段)。
    pub left_context: String,
}

impl CommitSummary {
    /// 短期记忆权重:明确选中算 1,隐含落定(空格首选、到长自动落定)算半权。
    pub fn weight(&self) -> f32 {
        if self.explicit { 1.0 } else { 0.5 }
    }

    /// 是否明确选了非首选项。
    pub fn non_preferred(&self) -> bool {
        self.explicit && self.selected_index > 0
    }
}

/// 这次提交对应的候选选择事实。
///
/// `None` 表示不产生短期记忆绑定:快捷项、固定项、动作和原样落定都不是
/// 「用户在这个键下选了这个词」的证据。
#[derive(Clone, Debug, PartialEq)]
pub struct CommitSelection {
    /// 选中候选在发布名单里的位置。
    pub index: usize,
    /// 是否是用户明确选中。
    pub explicit: bool,
    /// 用户实际敲下的前缀(含隔音符),原样保存,由消费方统一小写。
    pub typed: String,
}

/// 一次提交的完整意图。
///
/// `candidate_id` 只在 `pool_revision` 内有效,用于提交当时校验;整理后即可
/// 销毁。`canonical_text` 是学习与规范读音用的字形,`committed_text` 是真正
/// 写入文档的显示文本(简繁转换后的繁体只在这里出现)。
#[derive(Clone, Debug, PartialEq)]
pub struct CommitIntent {
    pub commit_id: CommitId,
    pub composition_id: CompositionId,
    pub ordinal: u64,
    pub publication_revision: PublicationRevision,
    pub pool_revision: PoolRevision,
    pub candidate_id: CandidateId,
    pub scheme: &'static str,
    /// 本次提交覆盖的原始组合字节区间。
    pub raw_span: (usize, usize),
    /// 本次候选吃掉的原始组合字节区间。
    pub consumed_range: (usize, usize),
    pub canonical_text: String,
    pub committed_text: String,
    pub learn_policy: LearnPolicy,
    pub intent_proof: IntentProof,
    /// 应用/窗口作用域标识(宿主 exe 名),不含正文。
    pub scope: String,
    pub privacy_generation: u64,
    /// 本次提交对应的候选选择;原样落定、快捷项与动作不在其中。
    pub selection: Option<CommitSelection>,
    pub learning_delta: LearningDelta,
}

impl CommitIntent {
    /// 这次提交是否来自用户的显式动作(而不是引擎自动落定)。
    ///
    /// 同时要求意图证明与候选选择都指向显式动作:自动落定的标点/长度上限/
    /// 失焦提交即使带着内部选择,也不能冒充用户手工确认。
    pub fn explicit_evidence(&self) -> bool {
        self.intent_proof.is_explicit()
            && self
                .selection
                .as_ref()
                .is_none_or(|selection| selection.explicit)
    }

    /// 这次提交的学习证据来源。
    ///
    /// * [`CommitExecutionMode::DeferredAckExplicitOnly`]:显式动作 → 手工词库,
    ///   其余 → 可撤销自动证据;
    /// * 兼容模式(Immediate/DeferredAck):保持旧行为,统一按手工来源处理,
    ///   让旧调用方与既有回放逐比特一致。
    pub fn learning_source(&self, mode: CommitExecutionMode) -> EntrySource {
        match mode {
            CommitExecutionMode::Immediate | CommitExecutionMode::DeferredAck => {
                EntrySource::Manual
            }
            CommitExecutionMode::DeferredAckExplicitOnly => {
                if self.explicit_evidence() {
                    EntrySource::Manual
                } else {
                    EntrySource::Auto
                }
            }
        }
    }

    /// 转成事务账本所需的元数据。
    pub fn ledger_spec(&self, prepared_at: u64, expires_at: Option<u64>) -> CommitSpec {
        CommitSpec {
            commit_id: self.commit_id,
            composition_id: self.composition_id,
            ordinal: self.ordinal,
            privacy_generation: self.privacy_generation,
            prepared_at,
            expires_at,
        }
    }
}

/// 按序执行一份学习增量。结果与逐条直接调用旧 `user_learn` 相同。
pub fn apply_learning_delta(user: &mut UserDict, delta: &LearningDelta) {
    apply_learning_delta_with_source(user, delta, EntrySource::Manual);
}

/// 按来源执行一份学习增量。
///
/// 执行顺序与 [`apply_learning_delta`] 逐条一致,`source` 只决定这份证据在
/// 导出边界上的可见性:每执行一条动作后把**执行后的状态**登记进来源账本,
/// 自动来源因此永远不会出现在明文 `user.tsv` 里;之后任何显式写入推进了
/// 该词条的计数,账本自动失效,导出恢复。
///
/// 这是自动确认事件进入共享词库的唯一入口,`commit_coordinator` /
/// `commit_intent` / `commit_context` 都走这里,不再直接调用旧 `user_learn`。
pub fn apply_learning_delta_with_source(
    user: &mut UserDict,
    delta: &LearningDelta,
    source: EntrySource,
) {
    for action in delta.actions() {
        if source.is_exportable() {
            // 显式写入让手工证据优先:同一事实的自动/旧档案标记立即失效。
            user.clear_action_origin(action);
        } else if !user.origin_admits(action) {
            // 自动证据进共享词库前必须先能登记来源:账本满额时宁可少学一条,
            // 也不能留下会被明文导出的无来源记录。
            continue;
        }
        user.learn_action(action);
        user.mark_action_origin(action, source);
    }
}

impl Engine {
    /// 切换提交执行模式。默认 [`CommitExecutionMode::Immediate`]。
    pub fn set_commit_execution_mode(&mut self, mode: CommitExecutionMode) {
        self.commit_mode = mode;
    }

    /// 当前提交执行模式。
    pub const fn commit_execution_mode(&self) -> CommitExecutionMode {
        self.commit_mode
    }

    /// 等待宿主确认的提交意图,按登记顺序。
    ///
    /// 只读快照:事务仍在账本里,ACK 或丢弃后才会结束。隐私切换或过期清理
    /// 会立即从这里移除。
    pub fn pending_commit_intents(&self) -> &[CommitIntent] {
        &self.pending_commits
    }

    /// 等待确认的提交 id 快照(不改变事务状态)。
    pub fn take_pending_commit_ids(&self) -> Vec<CommitId> {
        self.pending_commits
            .iter()
            .map(|intent| intent.commit_id)
            .collect()
    }

    /// 按 id 查询待确认意图。
    pub fn pending_commit(&self, commit_id: CommitId) -> Option<&CommitIntent> {
        self.pending_commits
            .iter()
            .find(|intent| intent.commit_id == commit_id)
    }

    /// 一条提交当前的事务状态;账本保留终态记录供重连重放判重。
    pub fn commit_state(&self, commit_id: CommitId) -> Option<CommitState> {
        self.commits.state(commit_id)
    }

    /// 宿主确认写回。
    ///
    /// 只有第一次 `Proposed → Applied` 迁移会执行该提交的学习增量;重复 ACK、
    /// 乱序 ACK、已丢弃/已撤回的提交都不会再改共享用户词库。过期与隐私代次
    /// 失配在这里也会落成 `Discarded`,即使调用方没有先跑清理。
    pub fn acknowledge_commit(
        &mut self,
        commit_id: CommitId,
        proof: WriteProof,
    ) -> Option<CommitTransition> {
        let now = crate::user::now();
        let generation = self.access.privacy_generation;
        let transition = self
            .commits
            .acknowledge(commit_id, proof, now, generation)?;
        if transition.applies_learning() {
            if let Some(intent) = self.remove_pending_intent(commit_id) {
                self.apply_intent_learning(&intent);
            }
        } else if transition.state.is_terminal() {
            self.remove_pending_intent(commit_id);
        }
        Some(transition)
    }

    /// 最近一次真正应用学习的提交身份。
    pub fn last_applied_commit(&self) -> Option<CommitId> {
        self.last_applied_commit
    }

    /// 最近一次登记的提交身份(含仍在等待 ACK 的提案)。
    ///
    /// 神经缓存在上屏时就要绑定事件号,不能等 ACK 之后;撤回时同一个
    /// `CommitId` 再从缓存里精确取回事件。
    pub fn last_commit_id(&self) -> Option<CommitId> {
        self.latest_commit_id
    }

    /// 取走已撤回、待同步撤回神经缓存的提交身份。
    ///
    /// 撤回词库与撤回神经缓存必须成对:调用方拿到这些身份后应立即
    /// 通知 `NeuralCache`;重复通知幂等。
    pub fn take_revoked_commits(&mut self) -> Vec<CommitId> {
        std::mem::take(&mut self.revoked_commits)
    }

    /// 写入提交作用域的会话/实例/焦点身份;由 Server 在应答绑定前更新。
    pub fn set_commit_scope(&mut self, session: u64, incarnation: u64, focus_epoch: u64) {
        let previous = self.commit_scope;
        self.commit_scope = lueying_memory::provenance::CommitScope::new(
            session,
            incarnation,
            focus_epoch,
            &self.host,
        );
        if previous != self.commit_scope {
            self.break_continuity(lueying_memory::provenance::ChainBreak::FocusChanged);
        }
    }

    /// 宿主层发现无法映射的选区移动/外部编辑时主动断链。
    ///
    /// 断链只阻止跨片段学习与负反馈;正常输入继续,已有学习不回滚。
    pub fn invalidate_continuity(&mut self) {
        self.break_continuity(lueying_memory::provenance::ChainBreak::UnknownSelection);
    }

    /// 当前提交作用域身份(不含宿主正文)。
    pub fn current_commit_scope(&self) -> lueying_memory::provenance::CommitScope {
        lueying_memory::provenance::CommitScope::new(
            self.commit_scope.session,
            self.commit_scope.incarnation,
            self.commit_scope.focus_epoch,
            &self.host,
        )
    }

    /// 丢弃一个尚未生效的提交。
    ///
    /// `SharedUser` 保持零变化;重复丢弃幂等;已生效提交只能用撤回表达。
    /// 丢弃的提案不再占据连续链,神经缓存对应事件也一起撤回。
    pub fn discard_commit(
        &mut self,
        commit_id: CommitId,
        reason: DiscardReason,
    ) -> Option<CommitTransition> {
        let transition = self.commits.discard(commit_id, reason)?;
        if transition.state.is_terminal() {
            self.remove_pending_intent(commit_id);
            self.continuity.forget(commit_id);
            self.note_neural_revocation(commit_id);
        }
        Some(transition)
    }

    /// 丢弃所有超过确认窗口的待确认提交;重复调用返回空列表。
    pub fn expire_pending_commits(&mut self) -> Vec<CommitTransition> {
        let now = crate::user::now();
        let transitions = self.commits.expire_before(now);
        self.release_transitions(&transitions);
        transitions
    }

    /// 显式撤回一次提交:事务身份立即进入 `Revoked`,该提交派生出的全部
    /// 学习结果按贡献账本精确撤销;重复撤回、旧代次撤回都不二次扣分。
    pub fn withdraw_commit(
        &mut self,
        commit_id: CommitId,
        cause: WithdrawCause,
    ) -> Option<CommitTransition> {
        let transition = self.commits.withdraw(commit_id, cause)?;
        if transition.state.is_terminal() {
            self.remove_pending_intent(commit_id);
        }
        if matches!(
            transition.outcome,
            lueying_memory::transaction::TransitionOutcome::Revoked(_)
        ) {
            self.withdraw_derived(commit_id, cause, WithdrawScope::Full);
        }
        Some(transition)
    }

    /// 隐私代次推进:丢弃旧代次的待确认提交。
    pub(crate) fn revoke_commits_for_privacy(&mut self, generation: u64) {
        let transitions = self.commits.revoke_privacy_generation(generation);
        self.release_transitions(&transitions);
    }

    /// 组装一次提交意图。组合身份在首段提交时分配,`ordinal` 按段递增。
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn make_commit_intent(
        &mut self,
        candidate_id: CandidateId,
        raw: String,
        consumed_range: (usize, usize),
        canonical_text: String,
        committed_text: String,
        learn_policy: LearnPolicy,
        intent_proof: IntentProof,
        selection: Option<CommitSelection>,
        learning_delta: LearningDelta,
    ) -> CommitIntent {
        // 当前组合还没有落定过任何一段:这是新组合的第一段提交。上一轮组合
        // 结束时不必改 `input_edit` 的状态,这里按 `comp_committed` 重新起号。
        if self.composition_id.is_some() && !self.comp_committed {
            self.composition_id = None;
            self.composition_ordinal = 0;
        }
        let composition_id = match self.composition_id {
            Some(id) => id,
            None => {
                let id = self.identity.next_composition();
                self.composition_id = Some(id);
                id
            }
        };
        self.composition_ordinal = self.composition_ordinal.saturating_add(1);
        let raw_span = (0, raw.len());
        CommitIntent {
            commit_id: self.identity.next_commit(),
            composition_id,
            ordinal: self.composition_ordinal,
            publication_revision: PublicationRevision(self.rev),
            pool_revision: PoolRevision(self.rev),
            candidate_id,
            scheme: self.scheme.manifest().id,
            raw_span,
            consumed_range,
            canonical_text,
            committed_text,
            learn_policy,
            intent_proof,
            scope: self.host.clone(),
            privacy_generation: self.access.privacy_generation,
            selection,
            learning_delta,
        }
    }

    /// 最近一次提交的只读摘要。
    ///
    /// 短期记忆与学习证据必须读这一份,而不是在 Server 侧重新猜「这个键会选
    /// 哪个词」:按键如何落定、选了哪条、是否明确、该不该学习,都只有 Core
    /// 知道。原样落定、快捷项与动作候选不会产生摘要。
    pub fn last_commit_summary(&self) -> Option<CommitSummary> {
        self.commit_summary.clone()
    }

    /// 登记并(在兼容模式下)立即确认一份提交意图。
    pub(crate) fn dispatch_commit_intent(&mut self, intent: CommitIntent) {
        let now = crate::user::now();
        // 提交前的左邻上下文:本方法在上屏片段并进上下文之前调用。
        self.commit_summary = Some(CommitSummary {
            commit_id: intent.commit_id,
            canonical_text: intent.canonical_text.clone(),
            committed_text: intent.committed_text.clone(),
            learning_key: intent
                .selection
                .as_ref()
                .map(|selection| selection.typed.to_ascii_lowercase()),
            selected_index: intent
                .selection
                .as_ref()
                .map_or(0, |selection| selection.index),
            explicit: intent
                .selection
                .as_ref()
                .is_some_and(|selection| selection.explicit),
            left_context: self.context.clone(),
        });
        let expires_at = Some(now.saturating_add(PENDING_COMMIT_TTL_SECS));
        self.commits.prepare(intent.ledger_spec(now, expires_at));
        self.latest_commit_id = Some(intent.commit_id);
        // 提议阶段就记下锚点:宿主可能先删掉刚写回的片段、ACK 随后才到。
        // 学习贡献仍在确认后才登记;丢弃/过期会同时移除锚点。
        self.register_commit_anchor(&intent);
        match self.commit_mode {
            CommitExecutionMode::Immediate => {
                let generation = self.access.privacy_generation;
                let applied = self
                    .commits
                    .acknowledge(
                        intent.commit_id,
                        WriteProof::ImmediateCompat,
                        now,
                        generation,
                    )
                    .is_some_and(|transition| transition.applies_learning());
                if applied {
                    self.apply_intent_learning(&intent);
                }
            }
            CommitExecutionMode::DeferredAck | CommitExecutionMode::DeferredAckExplicitOnly => {
                self.unbound_output_commits.push(intent.commit_id);
                self.pending_commits.push(intent);
            }
        }
    }

    pub(crate) fn remove_pending_intent(&mut self, commit_id: CommitId) -> Option<CommitIntent> {
        let at = self
            .pending_commits
            .iter()
            .position(|intent| intent.commit_id == commit_id)?;
        Some(self.pending_commits.remove(at))
    }

    fn release_transitions(&mut self, transitions: &[CommitTransition]) {
        for transition in transitions {
            self.remove_pending_intent(transition.commit_id);
            self.continuity.forget(transition.commit_id);
            self.note_neural_revocation(transition.commit_id);
        }
    }
}
