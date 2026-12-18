//! 提交事务协调器:把一次应答里的上屏片段与 Core 的待确认提交精确绑定,
//! 再按宿主写回证明决定学习增量是否生效。
//!
//! 设计要点(规格 4.7 / 4.8):
//!
//! * 每个 v5 应答里的 [`CommitPart`] 都带真实 [`WireCommitId`]、`utf16_len`
//!   与 `ordinal`;同一批出站片段共享一个单调递增的 `batch_id`。
//! * TSF 只在真实编辑会话结束后回 [`lueying_protocol::CommitAckBatch`];
//!   Server 校验会话、实例世代、焦点代次与批次号后才动共享词库。
//! * 只有 `Applied` 才推进确认账与确认事件;`AppliedPartial` 一律不晋升。
//!   生产模式(`DeferredAckExplicitOnly`)下任何 ACK 都不改共享词库:
//!   `Applied` 只产生一条 confirmed intent,显式动作仅提高事件证据等级。
//!   失败、取消、模糊、过期与旧实例全部丢弃,`SharedUser` 始终零变化。
//!   重复/乱序 ACK 幂等。
//! * `EndCompositionFailed` 暂不晋升:批次留在待重验队列,等下一次带
//!   `Applied` 的确认或超时清理。
//! * v3/v4 旧客户端没有写回证明:提交照常上屏,但待确认意图在应答发出后
//!   立即丢弃,绝不把无证明的旧协议写入长期词库。
//! * 切焦点、隐私切换、会话销毁都会清理过期批次;确认窗口与规格 2.7 一致。

use std::collections::{BTreeMap, BTreeSet, VecDeque};

use lueying_core::{CommitExecutionMode, CommitIntent, Engine};
use lueying_memory::event::{CommitId, DiscardReason, IntentProof, WriteProof};
use lueying_protocol::{
    CommitAckBatch, CommitBatchMeta, CommitPart, Reply, WireCommitId, WireWriteProof,
};

/// 每会话最多保留的待确认批次。规格 4.9 的首版实验值;超出时最老的批次
/// 按过期丢弃,绝不让无界队列吃掉内存。
pub const MAX_PENDING_BATCHES: usize = 64;

/// 已确认提交身份的墓碑上限。只用于拒绝重复/迟到的重放确认。
const MAX_CONFIRMED_TOMBSTONES: usize = 2048;

/// 确认证据级别。
///
/// 它回答的是「这次上屏是用户主动选的,还是引擎替用户落定的」。
/// 长期记忆只接受可信宿主写回证明之后的确认;级别再决定这次证据有多强:
///
/// * [`Self::ExplicitPick`] / [`Self::EnterConfirm`]:用户主动动作,强证据,
///   首次确认即可晋升;
/// * [`Self::DefaultTop1`]:用户没动,默认首选被空格/标点直接上屏。单次绝不
///   自强化,必须跨会话重复确认才升权;
/// * [`Self::PhraseBuild`] / [`Self::AutoCommit`]:引擎自动落定,弱证据,
///   同样必须跨会话重复确认。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
pub enum ConfirmationGrade {
    /// 用户主动点选/数字选中候选。
    ExplicitPick,
    /// 回车确认原样输入。
    EnterConfirm,
    /// 分段连续上屏后自动合成的整句。
    PhraseBuild,
    /// 默认自动首选(index 0 且非显式)。
    DefaultTop1,
    /// 标点/失焦/长度上限等自动落定。
    AutoCommit,
}

impl ConfirmationGrade {
    /// 从 Core 的提交意图判定级别。
    ///
    /// 只读 `intent_proof` 与真实的候选选择;没有任何猜测字段。
    /// 快捷项/动作/原样落定没有 `selection`,一律按自动落定处理。
    pub fn of(intent: &CommitIntent) -> Self {
        match intent.intent_proof {
            IntentProof::ExplicitSelection | IntentProof::EnglishConfirm => Self::ExplicitPick,
            IntentProof::EnterConfirm => Self::EnterConfirm,
            IntentProof::PhraseBuild => Self::PhraseBuild,
            IntentProof::AutoCommit => match &intent.selection {
                Some(selection) if selection.index == 0 && !selection.explicit => Self::DefaultTop1,
                _ => Self::AutoCommit,
            },
        }
    }

    /// 是否是用户主动动作(强证据)。
    pub const fn is_strong(self) -> bool {
        self.required_confirmations() == 1 && self.required_sessions() == 1
    }

    /// 晋升需要的独立确认次数。弱证据单次限幅:一次绝不晋升。
    pub const fn required_confirmations(self) -> u32 {
        match self {
            Self::ExplicitPick | Self::EnterConfirm => 1,
            Self::DefaultTop1 => 2,
            Self::PhraseBuild | Self::AutoCommit => 3,
        }
    }

    /// 晋升需要出现过的独立会话数。默认首选/自动落定必须跨会话。
    pub const fn required_sessions(self) -> usize {
        match self {
            Self::ExplicitPick | Self::EnterConfirm => 1,
            Self::DefaultTop1 | Self::PhraseBuild | Self::AutoCommit => 2,
        }
    }

    /// 诊断用名字;只含固定文本,不含正文。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitPick => "explicit-pick",
            Self::EnterConfirm => "enter-confirm",
            Self::PhraseBuild => "phrase-build",
            Self::DefaultTop1 => "default-top1",
            Self::AutoCommit => "auto-commit",
        }
    }
}

/// 一次已由宿主写回证明确认、可以进入长期记忆的提交。
///
/// 只保存身份、学习增量与证据级别;不保存任何正文诊断。
#[derive(Clone, Debug, PartialEq)]
pub struct ConfirmedCommit {
    pub intent: CommitIntent,
    pub grade: ConfirmationGrade,
}

/// 批次确认窗口。与 Core 的待确认提交窗口一致(规格 2.7 的 60 秒),
/// 这里只用于清理已经不可能再收到 ACK 的批次。
const BATCH_TTL_SECS: u64 = 60;

/// 神经缓存事件号与提交身份的有界双向索引。
///
/// `CommitId` 是词库侧的唯一身份,`event_id` 是推理线程神经缓存里的槽位。
/// 撤回时两边必须成对:词库已经忘了这次提交,神经缓存不能还记着它。
/// 已撤回的提交留下有界墓碑,旧 ACK/重连回放不能再把它绑回缓存。
#[derive(Clone, Debug, Default)]
pub struct NeuralBindings {
    by_commit: BTreeMap<CommitId, u64>,
    by_event: BTreeMap<u64, CommitId>,
    order: VecDeque<CommitId>,
    revoked: BTreeSet<CommitId>,
    revoked_order: VecDeque<CommitId>,
}

/// 同时保留的神经事件绑定上限。
const MAX_NEURAL_BINDINGS: usize = 512;
/// 已撤回提交墓碑上限;只用于拒绝旧 ACK 的复活。
const MAX_NEURAL_TOMBSTONES: usize = 1024;

impl NeuralBindings {
    pub fn new() -> Self {
        Self::default()
    }

    /// 绑定一次提交与神经事件。已撤回的提交拒绝重新绑定。
    pub fn bind(&mut self, commit_id: CommitId, event_id: u64) -> bool {
        if self.revoked.contains(&commit_id) {
            return false;
        }
        if let Some(previous) = self.by_commit.insert(commit_id, event_id) {
            self.by_event.remove(&previous);
            self.order.retain(|id| *id != commit_id);
        }
        if let Some(previous) = self.by_event.insert(event_id, commit_id) {
            self.by_commit.remove(&previous);
            self.order.retain(|id| *id != previous);
        }
        self.order.push_back(commit_id);
        while self.order.len() > MAX_NEURAL_BINDINGS {
            if let Some(oldest) = self.order.pop_front()
                && let Some(event) = self.by_commit.remove(&oldest)
            {
                self.by_event.remove(&event);
            }
        }
        true
    }

    /// 提交身份对应的神经事件号。
    pub fn event_for(&self, commit_id: CommitId) -> Option<u64> {
        self.by_commit.get(&commit_id).copied()
    }

    /// 撤回提交身份:取出事件号并记墓碑。重复撤回返回 `None`。
    pub fn withdraw(&mut self, commit_id: CommitId) -> Option<u64> {
        self.remember_revoked(commit_id);
        let event = self.by_commit.remove(&commit_id)?;
        self.by_event.remove(&event);
        self.order.retain(|id| *id != commit_id);
        Some(event)
    }

    /// 事件号已被另一条撤回路径取走时,清掉它的反向绑定。
    pub fn forget_event(&mut self, event_id: u64) {
        if let Some(commit_id) = self.by_event.remove(&event_id) {
            self.by_commit.remove(&commit_id);
            self.order.retain(|id| *id != commit_id);
        }
    }

    pub fn clear(&mut self) {
        self.by_commit.clear();
        self.by_event.clear();
        self.order.clear();
    }

    pub fn len(&self) -> usize {
        self.by_commit.len()
    }

    pub fn is_empty(&self) -> bool {
        self.by_commit.is_empty()
    }

    fn remember_revoked(&mut self, commit_id: CommitId) {
        if self.revoked.insert(commit_id) {
            self.revoked_order.push_back(commit_id);
        }
        while self.revoked_order.len() > MAX_NEURAL_TOMBSTONES {
            if let Some(oldest) = self.revoked_order.pop_front() {
                self.revoked.remove(&oldest);
            }
        }
    }
}

/// 一次 ACK 的处理计数。只含数字,可以安全写进日志。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct AckTotals {
    /// 首次确认并推进确认账的片段数(生产模式不改共享词库)。
    pub applied: usize,
    /// 丢弃(失败/取消/模糊/过期)的片段数。
    pub discarded: usize,
    /// 正文已写入但收组句失败,留待重验的片段数。
    pub reverify: usize,
    /// `AppliedPartial` 证明不足、暂不晋升学习的片段数。
    ///
    /// 部分写回不能证明完整意图已落地,一律不学:它们进重验队列,
    /// 只有后续随另一批到达的完整 `Applied` 才能完成确认。
    pub partial_unproven: usize,
    /// 未知批次、旧实例、重复 ID 等被忽略的条目数。
    pub ignored: usize,
}

/// 一次出站绑定的结果。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BindOutcome {
    /// 本应答新建的批次号;没有可确认片段时为 `None`。
    pub batch_id: Option<u64>,
    /// 绑定到真实提交身份的片段数。
    pub bound: usize,
    /// 旧协议路径当场作废的待确认意图数。
    pub retired: usize,
}

struct Batch {
    meta: CommitBatchMeta,
    commit_ids: Vec<CommitId>,
    created_at: u64,
    /// 正在等待重新验证(`EndCompositionFailed`)而不是首次确认。
    awaiting_reverify: bool,
}

/// 一个会话的提交事务协调器。
///
/// 只保存身份、状态与时间戳,不保存正文;生命周期跟会话实例走。
pub struct CommitCoordinator {
    session: u64,
    incarnation: u64,
    wire_version: u32,
    next_batch_id: u64,
    batches: VecDeque<Batch>,
    /// 因失败/丢弃/过期/撤回而不得再产生神经记忆的提交身份。
    revoked: Vec<CommitId>,
    /// 首次确认的提交及其证据级别。生产模式不把学习增量写进共享词库,
    /// 但确认事件仍只交付一次;调用方据此构造长期记忆事件。
    confirmed: Vec<ConfirmedCommit>,
    /// 已确认提交身份的有界墓碑:重复/迟到的确认重放不得重复计数。
    confirmed_ids: VecDeque<CommitId>,
    /// 被墓碑拒绝的重复确认次数(诊断计数)。
    duplicate_confirmations: u64,
}

impl CommitCoordinator {
    pub fn new(session: u64, incarnation: u64, wire_version: u32) -> Self {
        Self {
            session,
            incarnation,
            wire_version,
            // 0 保留给「没有批次」,真实批次从 1 开始。
            next_batch_id: 1,
            batches: VecDeque::new(),
            revoked: Vec::new(),
            confirmed: Vec::new(),
            confirmed_ids: VecDeque::new(),
            duplicate_confirmations: 0,
        }
    }

    /// 连接建立后由管道线程写入真实线上版本。
    pub fn set_wire_version(&mut self, wire_version: u32) {
        self.wire_version = wire_version;
    }

    pub const fn wire_version(&self) -> u32 {
        self.wire_version
    }

    /// v5 才有逐片段写回证明;v3/v4 没有。
    pub const fn uses_write_proof(&self) -> bool {
        self.wire_version >= lueying_protocol::PROTOCOL_VERSION
    }

    /// 取走需要同步撤回神经缓存的提交身份。取走即清空,重复通知幂等。
    pub fn take_revocations(&mut self) -> Vec<CommitId> {
        std::mem::take(&mut self.revoked)
    }

    /// 取走本次 ACK 首次确认的提交意图。取走即清空;调用方据此构造长期
    /// 记忆事件与学习增量,绝不读取未确认的正文。
    pub fn take_confirmed_commits(&mut self) -> Vec<CommitIntent> {
        self.take_confirmed_learning()
            .into_iter()
            .map(|confirmed| confirmed.intent)
            .collect()
    }

    /// 取走本次 ACK 首次确认的提交及其证据级别。
    ///
    /// 只有首次确认、且没有被随后撤回的提交才会在这里出现;取走即清空,
    /// 重复调用不会重复计数。生产模式下确认事件不修改共享词库。
    pub fn take_confirmed_learning(&mut self) -> Vec<ConfirmedCommit> {
        std::mem::take(&mut self.confirmed)
    }

    /// 等待调用方取走的已确认提交数。
    pub fn confirmed_count(&self) -> usize {
        self.confirmed.len()
    }

    /// 被墓碑拒绝的重复确认次数。
    pub const fn duplicate_confirmations(&self) -> u64 {
        self.duplicate_confirmations
    }

    fn note_confirmed(&mut self, intent: CommitIntent) {
        if self.is_confirmed(intent.commit_id) {
            // 同一提交的确认重试必须幂等:绝不重复交给长期记忆。
            self.duplicate_confirmations = self.duplicate_confirmations.saturating_add(1);
            return;
        }
        let grade = ConfirmationGrade::of(&intent);
        if self.confirmed.len() >= MAX_PENDING_BATCHES {
            self.confirmed.remove(0);
        }
        self.remember_confirmed(intent.commit_id);
        self.confirmed.push(ConfirmedCommit { intent, grade });
    }

    /// 提交是否已经被确认过(仍在待取队列或已在墓碑里)。
    fn is_confirmed(&self, commit_id: CommitId) -> bool {
        self.confirmed_ids.contains(&commit_id)
            || self
                .confirmed
                .iter()
                .any(|confirmed| confirmed.intent.commit_id == commit_id)
    }

    fn remember_confirmed(&mut self, commit_id: CommitId) {
        if !self.confirmed_ids.contains(&commit_id) {
            self.confirmed_ids.push_back(commit_id);
        }
        while self.confirmed_ids.len() > MAX_CONFIRMED_TOMBSTONES {
            self.confirmed_ids.pop_front();
        }
    }

    /// 记下一条不得再产生长期/神经记忆的提交。重复记录合并。
    ///
    /// 撤回必须同时清掉「已确认但尚未被取走」的意图:短时撤回与过期撤回
    /// 都不能在撤回之后才被长期记忆捡走。
    fn note_revocation(&mut self, commit_id: CommitId) {
        if !self.revoked.contains(&commit_id) {
            self.revoked.push(commit_id);
        }
        self.confirmed
            .retain(|confirmed| confirmed.intent.commit_id != commit_id);
        self.remember_confirmed(commit_id);
    }

    /// 会话上线时切到延迟确认模式。
    ///
    /// v3/v4 也走延迟模式:它们不会回 ACK,待确认意图在应答发出后立即作废,
    /// 基础输入与旧词库读取不受影响,但不会产生新的长期自动学习。
    /// 生产入口:延迟到宿主写回证明之后确认,且**不向共享词库学习**。
    ///
    /// ACK 只推进确认账、锚点与一条 confirmed intent;用户显式动作(点选/
    /// 回车/英文确认)只提高事件证据等级,默认首选、自动落定、分段造词也
    /// 不写共享词频。共享 manual 只能由显式管理维护写入。
    pub fn defer_learning(engine: &mut Engine) {
        engine.set_commit_execution_mode(CommitExecutionMode::DeferredAckExplicitOnly);
    }

    /// 出站应答绑定:为每个能精确匹配的片段填真实身份,并登记一个批次。
    ///
    /// `focus_epoch` 是发出这份应答时的焦点代次。`now` 用绝对秒,便于单测
    /// 注入过期时间;生产路径用 [`now_secs`]。
    pub fn bind_reply(
        &mut self,
        engine: &mut Engine,
        focus_epoch: u64,
        reply: &mut Reply,
        now: u64,
    ) -> BindOutcome {
        self.sweep(engine, now);
        if reply.commits.is_empty() {
            reply.commit_parts.clear();
            reply.commit_batch = None;
            return BindOutcome::default();
        }
        // 重复绑定同一份应答:批次仍在就直接返回,不重复登记。
        if let Some(meta) = reply.commit_batch
            && self
                .batches
                .iter()
                .any(|batch| batch.meta.batch_id == meta.batch_id)
        {
            return BindOutcome {
                batch_id: Some(meta.batch_id),
                ..BindOutcome::default()
            };
        }
        // 旧协议没有写回证明:上屏照常,但任何待确认意图都不能留下。
        if !self.uses_write_proof() {
            let retired = engine.take_pending_commit_ids();
            for id in &retired {
                engine.discard_commit(*id, DiscardReason::Cancelled);
                self.note_revocation(*id);
            }
            reply.commit_parts = reply
                .commits
                .iter()
                .enumerate()
                .map(|(ordinal, text)| CommitPart::unassigned(text.clone(), ordinal as u32))
                .collect();
            reply.commit_batch = None;
            return BindOutcome {
                batch_id: None,
                bound: 0,
                retired: retired.len(),
            };
        }

        // 已经绑定到更早批次的意图不能再次成交;按登记顺序与应答文本精确匹配。
        let bound: BTreeSet<CommitId> = self
            .batches
            .iter()
            .flat_map(|batch| batch.commit_ids.iter().copied())
            .collect();
        let pending: Vec<(CommitId, String)> = engine
            .pending_commit_intents()
            .iter()
            .filter(|intent| !bound.contains(&intent.commit_id))
            .map(|intent| (intent.commit_id, intent.committed_text.clone()))
            .collect();
        let mut used = vec![false; pending.len()];
        let mut parts = Vec::with_capacity(reply.commits.len());
        let mut matched = Vec::new();
        for (ordinal, text) in reply.commits.iter().enumerate() {
            let found = pending
                .iter()
                .enumerate()
                .position(|(index, (_, committed))| !used[index] && committed == text);
            match found {
                Some(index) => {
                    used[index] = true;
                    let id = pending[index].0;
                    matched.push(id);
                    parts.push(CommitPart::new(wire_of(id), text.clone(), ordinal as u32));
                }
                None => parts.push(CommitPart::unassigned(text.clone(), ordinal as u32)),
            }
        }
        reply.commit_parts = parts;
        if matched.is_empty() {
            reply.commit_batch = None;
            return BindOutcome::default();
        }
        let batch_id = self.next_batch_id;
        self.next_batch_id = self.next_batch_id.saturating_add(1);
        let meta = CommitBatchMeta {
            session: self.session,
            incarnation: self.incarnation,
            focus_epoch,
            batch_id,
        };
        self.batches.push_back(Batch {
            meta,
            commit_ids: matched.clone(),
            created_at: now,
            awaiting_reverify: false,
        });
        reply.commit_batch = Some(meta);
        self.trim_oldest(engine);
        BindOutcome {
            batch_id: Some(batch_id),
            bound: matched.len(),
            retired: 0,
        }
    }

    /// 处理宿主写回证明。未知/重复/旧实例/过期批次都不改词库。
    ///
    /// `current_focus_epoch` 是会话此刻的焦点代次;与批次登记时不一致的
    /// ACK 视为过期写回,相关片段直接丢弃。
    pub fn acknowledge(
        &mut self,
        engine: &mut Engine,
        batch: &CommitAckBatch,
        current_focus_epoch: u64,
        now: u64,
    ) -> AckTotals {
        let mut totals = AckTotals::default();
        if batch.session != self.session {
            totals.ignored = batch.outcomes.len().max(1);
            return totals;
        }
        // 重连后旧实例的 ACK 绝不能落到新会话上,也不应顺手清理新会话。
        if batch.incarnation != self.incarnation {
            totals.ignored = batch.outcomes.len().max(1);
            return totals;
        }
        self.sweep(engine, now);
        let Some(position) = self
            .batches
            .iter()
            .position(|stored| stored.meta.batch_id == batch.batch_id)
        else {
            // 重复 ACK、未知批次或已经被清理的过期批次:幂等忽略。
            totals.ignored = batch.outcomes.len().max(1);
            return totals;
        };
        let stored = self.batches.remove(position).expect("刚找到的批次");
        if batch.focus_epoch != current_focus_epoch || batch.focus_epoch != stored.meta.focus_epoch
        {
            // 焦点已切换:写回证明属于旧输入范围,不能晋升学习。
            for id in stored.commit_ids {
                engine.discard_commit(id, DiscardReason::Expired);
                self.note_revocation(id);
                totals.discarded += 1;
            }
            return totals;
        }

        let mut resolved = BTreeSet::new();
        let mut reverify = Vec::new();
        for (wire_id, proof) in &batch.outcomes {
            let id = commit_id(*wire_id);
            if !stored.commit_ids.contains(&id) || !resolved.insert(id) {
                totals.ignored += 1;
                continue;
            }
            match proof {
                WireWriteProof::Applied => {
                    // ACK 会移除待确认意图;先留下这一份身份/学习增量,只有
                    // 真正执行了学习才交给长期记忆接入层。
                    let intent = engine.pending_commit(id).cloned();
                    let applied = engine
                        .acknowledge_commit(id, WriteProof::HostAck)
                        .is_some_and(|transition| transition.applies_learning());
                    if applied {
                        if let Some(intent) = intent {
                            self.note_confirmed(intent);
                        }
                        totals.applied += 1;
                    } else {
                        // 已生效、已丢弃或已过期:不再执行学习增量。终态提交
                        // 的神经缓存事件也要一起撤回,绝不能只忘词库。
                        if engine
                            .commit_state(id)
                            .is_some_and(|state| state.is_terminal())
                        {
                            self.note_revocation(id);
                        }
                        totals.ignored += 1;
                    }
                }
                WireWriteProof::AppliedPartial => {
                    // 部分写回不能证明「完整意图已写入」:粒度不明、消费区间
                    // 不明、文字是否全部落地也不明。这里绝不与 `Applied`
                    // 走同一学习分支:暂不晋升,留在重验队列里等完整证明。
                    // 已发生的模糊部分一律不学,宁可少学也不误学。
                    reverify.push(id);
                    totals.partial_unproven += 1;
                }
                WireWriteProof::EndCompositionFailed => {
                    // 正文可能已写入,但收组句失败:保留细分状态,等重验。
                    reverify.push(id);
                    totals.reverify += 1;
                }
                WireWriteProof::Failed => {
                    engine.discard_commit(id, DiscardReason::Failed);
                    self.note_revocation(id);
                    totals.discarded += 1;
                }
                WireWriteProof::Cancelled => {
                    engine.discard_commit(id, DiscardReason::Cancelled);
                    self.note_revocation(id);
                    totals.discarded += 1;
                }
                WireWriteProof::Ambiguous => {
                    engine.discard_commit(id, DiscardReason::Ambiguous);
                    self.note_revocation(id);
                    totals.discarded += 1;
                }
                WireWriteProof::Stale => {
                    engine.discard_commit(id, DiscardReason::Expired);
                    self.note_revocation(id);
                    totals.discarded += 1;
                }
            }
        }
        // 批次里没被提到的片段不能悬着等超时后误判;按模糊丢弃最安全。
        for id in stored.commit_ids {
            if !resolved.contains(&id) {
                engine.discard_commit(id, DiscardReason::Ambiguous);
                self.note_revocation(id);
                totals.discarded += 1;
            }
        }
        if !reverify.is_empty() {
            // 保留同一 batch_id,允许下一次带 Applied 的确认完成重验。
            self.batches.push_front(Batch {
                meta: stored.meta,
                commit_ids: reverify,
                created_at: stored.created_at,
                awaiting_reverify: true,
            });
            self.trim_oldest(engine);
        }
        totals
    }

    /// 切焦点、隐私切换或会话销毁时清空批次;相关片段一律丢弃。
    pub fn clear(&mut self, engine: &mut Engine, reason: DiscardReason) -> usize {
        let mut discarded = 0;
        while let Some(batch) = self.batches.pop_front() {
            for id in batch.commit_ids {
                engine.discard_commit(id, reason);
                self.note_revocation(id);
                discarded += 1;
            }
        }
        discarded
    }

    /// 等待首次确认的批次数。
    pub fn pending_batches(&self) -> usize {
        self.batches
            .iter()
            .filter(|batch| !batch.awaiting_reverify)
            .count()
    }

    /// 正文已写、收组句失败、等待重新验证的片段数。
    pub fn awaiting_reverify(&self) -> usize {
        self.batches
            .iter()
            .filter(|batch| batch.awaiting_reverify)
            .map(|batch| batch.commit_ids.len())
            .sum()
    }

    /// 清理超过确认窗口的批次,并让 Core 一起清掉过期提交。
    pub fn sweep(&mut self, engine: &mut Engine, now: u64) {
        for transition in engine.expire_pending_commits() {
            self.note_revocation(transition.commit_id);
        }
        let mut keep = VecDeque::with_capacity(self.batches.len());
        while let Some(batch) = self.batches.pop_front() {
            if now >= batch.created_at.saturating_add(BATCH_TTL_SECS) {
                for id in batch.commit_ids {
                    // 可能已经被 Core 的过期清理丢弃;重复丢弃幂等。
                    engine.discard_commit(id, DiscardReason::Expired);
                    self.note_revocation(id);
                }
            } else {
                keep.push_back(batch);
            }
        }
        self.batches = keep;
    }

    /// 批次过多时丢弃最老的一批。超限只可能来自宿主一直不回 ACK 的旧客户端。
    fn trim_oldest(&mut self, engine: &mut Engine) {
        while self.batches.len() > MAX_PENDING_BATCHES {
            let Some(batch) = self.batches.pop_front() else {
                break;
            };
            for id in batch.commit_ids {
                engine.discard_commit(id, DiscardReason::Expired);
                self.note_revocation(id);
            }
        }
    }
}

pub fn wire_of(id: CommitId) -> WireCommitId {
    WireCommitId {
        instance: id.instance,
        counter: id.counter,
    }
}

pub fn commit_id(wire: WireCommitId) -> CommitId {
    CommitId {
        instance: wire.instance,
        counter: wire.counter,
    }
}

/// 当前绝对秒。批次清理与 Core 的待确认窗口用同一时钟。
pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_secs())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use lueying_core::{Config, Engine, Key};
    use lueying_dict::Dictionary;
    use lueying_memory::event::{CommitState, WithdrawCause, WriteProof};
    use lueying_protocol::{CommitAckBatch, Reply};

    use super::*;

    const NOW: u64 = 1_000;
    const SESSION: u64 = 42;
    const INCARNATION: u64 = 7;

    /// 来源账本是进程级的内容寻址表:同一进程里的测试共享它。凡是会
    /// 断言"明文导出内容"的用例都必须串行,避免别的用例的自动证据串进来。
    static EXPORT_SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn export_serial() -> std::sync::MutexGuard<'static, ()> {
        EXPORT_SERIAL.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn engine() -> Engine {
        Engine::new(Arc::new(Dictionary::builtin()), Config::default())
    }

    fn snapshot(engine: &Engine) -> String {
        engine.export_user()
    }

    fn type_into(engine: &mut Engine, keys: &str) {
        for key in keys.chars() {
            engine.process(Key::Letter(key));
        }
    }

    /// 造一份应答:先让引擎产生提交意图,再像 Server 一样绑定。
    fn bound_reply(
        engine: &mut Engine,
        coordinator: &mut CommitCoordinator,
        keys: &str,
        pick: usize,
    ) -> Reply {
        type_into(engine, keys);
        let events = if pick == usize::MAX {
            engine.process(Key::Space)
        } else {
            engine.pick(pick)
        };
        let commits: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                lueying_core::Event::Commit(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        let mut reply = Reply {
            commits,
            ..Reply::default()
        };
        coordinator.bind_reply(engine, 0, &mut reply, NOW);
        reply
    }

    fn ack(reply: &Reply, proof: WireWriteProof) -> CommitAckBatch {
        let meta = reply.commit_batch.expect("批次");
        CommitAckBatch {
            session: meta.session,
            incarnation: meta.incarnation,
            focus_epoch: meta.focus_epoch,
            batch_id: meta.batch_id,
            outcomes: reply
                .commit_parts
                .iter()
                .filter(|part| part.commit_id.is_assigned())
                .map(|part| (part.commit_id, proof))
                .collect(),
        }
    }

    fn setup() -> (Engine, CommitCoordinator) {
        let mut engine = engine();
        CommitCoordinator::defer_learning(&mut engine);
        let coordinator = CommitCoordinator::new(SESSION, INCARNATION, 5);
        (engine, coordinator)
    }

    fn pick_text(engine: &Engine, index: usize) -> String {
        engine.candidates_detailed()[index].text.clone()
    }

    struct RewriteCommit;

    impl lueying_core::module::Module for RewriteCommit {
        fn manifest(&self) -> lueying_core::module::Manifest {
            lueying_core::module::Manifest {
                id: "test-rewrite",
                name: "测试改写",
                version: "1",
                capabilities: &[lueying_core::module::Capability::Commit],
                triggers: &[],
            }
        }

        fn commit(&self, _ctx: &lueying_core::module::CommitContext<'_>, text: &mut String) {
            if text == "你" {
                *text = "妳".into();
            }
        }
    }

    #[test]
    fn a_commit_time_rewrite_still_binds_to_the_real_commit_id() {
        // 模块在上屏阶段改写显示字形时,意图里的 committed_text 必须跟着
        // 更新;否则绑定按原文找不到意图,学习永远没有证明。
        let mut engine = Engine::new(Arc::new(Dictionary::builtin()), Config::default())
            .with_modules(Arc::new(
                lueying_core::module::Modules::new().register(Arc::new(RewriteCommit)),
            ));
        CommitCoordinator::defer_learning(&mut engine);
        let mut coordinator = CommitCoordinator::new(SESSION, INCARNATION, 5);
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let events = engine.pick(index);
        let shown = events
            .iter()
            .find_map(|event| match event {
                lueying_core::Event::Commit(text) => Some(text.clone()),
                _ => None,
            })
            .expect("上屏");
        assert_eq!(shown, "妳", "测试模块应改写显示字形");
        let mut reply = Reply {
            commits: vec![shown.clone()],
            ..Reply::default()
        };
        coordinator.bind_reply(&mut engine, 0, &mut reply, NOW);
        assert_eq!(reply.commit_parts.len(), 1);
        assert_eq!(reply.commit_parts[0].text, shown);
        assert!(reply.commit_parts[0].commit_id.is_assigned());
        assert!(reply.commit_batch.is_some());
    }

    #[test]
    fn a_normal_ack_confirms_exactly_once_without_touching_shared_learning() {
        let _serial = export_serial();
        let shared = std::sync::Arc::new(std::sync::RwLock::new(lueying_core::UserDict::new()));
        let mut engine = Engine::new(Arc::new(Dictionary::builtin()), Config::default())
            .with_user(std::sync::Arc::clone(&shared));
        CommitCoordinator::defer_learning(&mut engine);
        let mut coordinator = CommitCoordinator::new(SESSION, INCARNATION, 5);
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let (expected, revision) = (pick_text(&engine, index), snapshot(&engine));
        let before_revision = shared.read().unwrap().revision();
        let before_bytes = shared.read().unwrap().export();
        assert!(before_bytes.is_empty());
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        assert_eq!(reply.commits, std::slice::from_ref(&expected));
        assert_eq!(reply.commit_parts.len(), 1);
        assert!(reply.commit_parts[0].commit_id.is_assigned());
        assert_eq!(reply.commit_parts[0].text, expected);
        assert_eq!(reply.commit_parts[0].utf16_len, 1);
        assert!(reply.commit_batch.is_some());
        assert_eq!(snapshot(&engine), revision, "ACK 前词库不变");

        let commit_id = commit_id(reply.commit_parts[0].commit_id);
        let totals =
            coordinator.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW);
        assert_eq!(totals.applied, 1, "确认账只推进一次");
        // 生产模式:确认事件照常,共享 manual 零变化。
        assert_eq!(snapshot(&engine), revision, "ACK 不得修改共享词频");
        {
            let dict = shared.read().unwrap();
            assert_eq!(dict.revision(), before_revision, "共享词库修订号不得变化");
            assert_eq!(dict.export(), before_bytes, "共享 manual 字节不得变化");
        }
        let confirmed = coordinator.take_confirmed_learning();
        assert_eq!(confirmed.len(), 1, "强确认事件恰一");
        assert_eq!(confirmed[0].intent.commit_id, commit_id);
        assert_eq!(confirmed[0].grade, ConfirmationGrade::ExplicitPick);
        assert!(confirmed[0].grade.is_strong());
        assert!(
            coordinator.take_confirmed_learning().is_empty(),
            "取走后不得重复交给长期记忆"
        );

        // 重复 ACK 幂等:批次已经消费,不重复确认。
        let after = snapshot(&engine);
        let replay =
            coordinator.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW);
        assert_eq!(replay.applied, 0);
        assert_eq!(snapshot(&engine), after);
        assert!(coordinator.take_confirmed_learning().is_empty());
        assert_eq!(shared.read().unwrap().revision(), before_revision);
    }

    #[test]
    fn every_failure_proof_discards_without_touching_the_user_dict() {
        for proof in [
            WireWriteProof::Failed,
            WireWriteProof::Cancelled,
            WireWriteProof::Ambiguous,
            WireWriteProof::Stale,
        ] {
            let (mut engine, mut coordinator) = setup();
            type_into(&mut engine, "ni");
            let index = engine
                .candidates_detailed()
                .iter()
                .position(|cand| cand.text == "你")
                .expect("候选");
            let before = snapshot(&engine);
            let reply = bound_reply(&mut engine, &mut coordinator, "", index);
            let id = commit_id(reply.commit_parts[0].commit_id);
            let totals = coordinator.acknowledge(&mut engine, &ack(&reply, proof), 0, NOW);
            assert_eq!(totals.discarded, 1, "{proof:?} 必须丢弃");
            assert_eq!(snapshot(&engine), before, "{proof:?} 不得写词库");
            assert_eq!(engine.commit_state(id), Some(CommitState::Discarded));
            assert!(
                coordinator.take_confirmed_commits().is_empty(),
                "{proof:?} 绝不能进入长期记忆"
            );
        }
    }

    #[test]
    fn end_composition_failed_waits_for_reverification_instead_of_learning() {
        let _serial = export_serial();
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let before = snapshot(&engine);
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        let totals = coordinator.acknowledge(
            &mut engine,
            &ack(&reply, WireWriteProof::EndCompositionFailed),
            0,
            NOW,
        );
        assert_eq!(totals.reverify, 1);
        assert_eq!(snapshot(&engine), before, "收组句失败时暂不晋升");
        assert_eq!(coordinator.awaiting_reverify(), 1);

        // 重新验证带 Applied:同一 batch_id 仍可完成确认;共享词库零变化。
        let totals =
            coordinator.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW);
        assert_eq!(totals.applied, 1);
        assert_eq!(coordinator.awaiting_reverify(), 0);
        assert_eq!(snapshot(&engine), before, "生产 ACK 不写共享词库");
        assert_eq!(
            coordinator.take_confirmed_learning().len(),
            1,
            "强确认事件恰一"
        );
    }

    #[test]
    fn a_stale_focus_epoch_is_ignored_and_discarded() {
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let before = snapshot(&engine);
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        let mut stale = ack(&reply, WireWriteProof::Applied);
        stale.focus_epoch = 9;
        let totals = coordinator.acknowledge(&mut engine, &stale, 9, NOW);
        assert_eq!(totals.applied, 0);
        assert_eq!(totals.discarded, 1);
        assert_eq!(snapshot(&engine), before);
    }

    #[test]
    fn an_old_incarnation_ack_never_touches_the_new_session() {
        let (mut engine, coordinator) = setup();
        let mut coordinator = coordinator;
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let before = snapshot(&engine);
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        let mut old = ack(&reply, WireWriteProof::Applied);
        old.incarnation = INCARNATION - 1;
        let totals = coordinator.acknowledge(&mut engine, &old, 0, NOW);
        assert_eq!(totals.applied, 0);
        assert!(totals.ignored > 0);
        assert_eq!(snapshot(&engine), before, "旧实例 ACK 不得写新会话词库");
    }

    #[test]
    fn a_batch_past_the_ack_window_never_applies() {
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let before = snapshot(&engine);
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        let late = NOW + BATCH_TTL_SECS;
        let totals =
            coordinator.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, late);
        assert_eq!(totals.applied, 0);
        assert_eq!(totals.ignored, 1, "过期批次按未知批次忽略");
        assert_eq!(snapshot(&engine), before);
    }

    #[test]
    fn out_of_order_and_partial_acks_are_idempotent() {
        let (mut engine, mut coordinator) = setup();
        // 两个独立批次:先选“你”,再起新组合选“好”。
        type_into(&mut engine, "ni");
        let first_index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let first = bound_reply(&mut engine, &mut coordinator, "", first_index);
        // 第二次提交前词库仍为零;先确认第二批(乱序)。
        type_into(&mut engine, "hao");
        let second_index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "好")
            .expect("候选");
        let second = bound_reply(&mut engine, &mut coordinator, "", second_index);
        assert_ne!(
            first.commit_batch.unwrap().batch_id,
            second.commit_batch.unwrap().batch_id
        );
        assert_eq!(
            first.commit_batch.unwrap().batch_id + 1,
            second.commit_batch.unwrap().batch_id
        );

        let b =
            coordinator.acknowledge(&mut engine, &ack(&second, WireWriteProof::Applied), 0, NOW);
        assert_eq!(b.applied, 1);
        let a = coordinator.acknowledge(&mut engine, &ack(&first, WireWriteProof::Applied), 0, NOW);
        assert_eq!(a.applied, 1);
        // 乱序重放两批:全部幂等。
        let replay_b =
            coordinator.acknowledge(&mut engine, &ack(&second, WireWriteProof::Applied), 0, NOW);
        let replay_a =
            coordinator.acknowledge(&mut engine, &ack(&first, WireWriteProof::Applied), 0, NOW);
        assert_eq!((replay_b.applied, replay_a.applied), (0, 0));
    }

    #[test]
    fn partial_proof_only_applies_the_exact_parts() {
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni'hao");
        let events = engine.process(Key::Punct(','));
        let commits: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                lueying_core::Event::Commit(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        let mut reply = Reply {
            commits,
            ..Reply::default()
        };
        coordinator.bind_reply(&mut engine, 0, &mut reply, NOW);
        assert!(reply.commit_parts.len() >= 2, "整句至少两段");
        let first = reply.commit_parts[0].commit_id;
        let batch = CommitAckBatch {
            session: SESSION,
            incarnation: INCARNATION,
            focus_epoch: 0,
            batch_id: reply.commit_batch.unwrap().batch_id,
            outcomes: vec![(first, WireWriteProof::Applied)],
        };
        let totals = coordinator.acknowledge(&mut engine, &batch, 0, NOW);
        assert_eq!(totals.applied, 1);
    }

    #[test]
    fn a_legacy_client_never_creates_unproven_learning() {
        let mut engine = engine();
        CommitCoordinator::defer_learning(&mut engine);
        let mut coordinator = CommitCoordinator::new(SESSION, INCARNATION, 4);
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let before = snapshot(&engine);
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        assert!(reply.commit_batch.is_none(), "v4 没有批次证明");
        assert!(
            reply
                .commit_parts
                .iter()
                .all(|part| part.commit_id == WireCommitId::UNASSIGNED),
            "旧协议不分配真实身份"
        );
        assert!(
            engine.pending_commit_intents().is_empty(),
            "旧协议不留待确认意图"
        );
        assert_eq!(snapshot(&engine), before, "旧协议不得写长期词库");
    }

    #[test]
    fn focus_loss_and_privacy_switch_clear_pending_batches() {
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        assert_eq!(coordinator.pending_batches(), 1);
        assert_eq!(coordinator.clear(&mut engine, DiscardReason::Cancelled), 1);
        assert_eq!(coordinator.pending_batches(), 0);
        // 清理后的 ACK 是未知批次,不生效。
        let before = snapshot(&engine);
        let totals =
            coordinator.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW);
        assert_eq!(totals.applied, 0);
        assert_eq!(snapshot(&engine), before);
    }

    #[test]
    fn pending_batches_are_bounded_and_oldest_are_discarded_safely() {
        let (mut engine, mut coordinator) = setup();
        let mut first = None;
        for _ in 0..(MAX_PENDING_BATCHES + 8) {
            type_into(&mut engine, "ni");
            let index = engine
                .candidates_detailed()
                .iter()
                .position(|cand| cand.text == "你")
                .expect("候选");
            let reply = bound_reply(&mut engine, &mut coordinator, "", index);
            if first.is_none() {
                first = Some(reply);
            }
        }
        assert_eq!(coordinator.pending_batches(), MAX_PENDING_BATCHES);
        let first = first.expect("第一批");
        let before = snapshot(&engine);
        let totals =
            coordinator.acknowledge(&mut engine, &ack(&first, WireWriteProof::Applied), 0, NOW);
        assert_eq!(totals.applied, 0, "被淘汰的旧批次不得再学习");
        assert_eq!(snapshot(&engine), before);
    }

    #[test]
    fn a_legacy_client_is_detected_from_the_wire_version() {
        let mut coordinator = CommitCoordinator::new(SESSION, INCARNATION, 5);
        assert!(coordinator.uses_write_proof());
        coordinator.set_wire_version(4);
        assert!(!coordinator.uses_write_proof());
    }

    #[test]
    fn failed_ack_reports_one_neural_revocation_and_never_revives() {
        let (mut engine, mut coordinator) = setup();
        let reply = bound_reply(&mut engine, &mut coordinator, "ni", usize::MAX);
        let commit_id = commit_id(reply.commit_parts[0].commit_id);
        let totals =
            coordinator.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Failed), 0, NOW);
        assert_eq!(totals.discarded, 1);
        assert_eq!(coordinator.take_revocations(), vec![commit_id]);
        assert!(
            coordinator.take_revocations().is_empty(),
            "取走后的撤回通知不再重复"
        );
        assert!(
            !engine
                .acknowledge_commit(commit_id, WriteProof::HostAck)
                .unwrap()
                .applies_learning(),
            "失败写回后的旧 ACK 不得晋升学习"
        );
        assert_eq!(engine.commit_state(commit_id), Some(CommitState::Discarded));

        let late =
            coordinator.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW);
        assert_eq!(late.ignored, 1, "批次已经处理过,重复 ACK 幂等忽略");
        assert!(coordinator.take_revocations().is_empty());
        assert_eq!(engine.commit_state(commit_id), Some(CommitState::Discarded));
    }

    #[test]
    fn old_ack_and_reconnect_replay_cannot_revive_a_withdrawn_commit() {
        let (mut engine, mut coordinator) = setup();
        let reply = bound_reply(&mut engine, &mut coordinator, "ni", usize::MAX);
        let commit_id = commit_id(reply.commit_parts[0].commit_id);
        assert!(
            coordinator
                .acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW)
                .applied
                == 1
        );
        assert!(
            engine
                .withdraw_commit(commit_id, WithdrawCause::HostUndo)
                .unwrap()
                .state
                == CommitState::Revoked
        );
        assert_eq!(engine.take_revoked_commits(), vec![commit_id]);

        // 旧 ACK 重放:批次已处理,词库保持撤回状态。
        let replay =
            coordinator.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW);
        assert_eq!(replay.ignored, 1);
        assert_eq!(engine.commit_state(commit_id), Some(CommitState::Revoked));
        assert!(
            !engine
                .acknowledge_commit(commit_id, WriteProof::HostAck)
                .unwrap()
                .applies_learning()
        );

        // 重连后的新实例回放同一条 ACK:实例世代不符,直接忽略。
        let mut reconnected = CommitCoordinator::new(SESSION, INCARNATION + 1, 5);
        let stale =
            reconnected.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW);
        assert_eq!(stale.ignored, 1);
        assert_eq!(engine.commit_state(commit_id), Some(CommitState::Revoked));
        assert!(reconnected.take_revocations().is_empty());
    }

    #[test]
    fn clearing_batches_reports_revocations_for_the_neural_cache() {
        let (mut engine, mut coordinator) = setup();
        let reply = bound_reply(&mut engine, &mut coordinator, "ni", usize::MAX);
        let commit_id = commit_id(reply.commit_parts[0].commit_id);
        assert_eq!(coordinator.clear(&mut engine, DiscardReason::Cancelled), 1);
        assert_eq!(coordinator.take_revocations(), vec![commit_id]);
        assert_eq!(coordinator.pending_batches(), 0);
    }

    #[test]
    fn neural_bindings_never_rebind_a_withdrawn_commit() {
        let mut bindings = NeuralBindings::new();
        let commit_id = CommitId {
            instance: 9,
            counter: 3,
        };
        assert!(bindings.bind(commit_id, 7));
        assert_eq!(bindings.event_for(commit_id), Some(7));
        assert_eq!(bindings.withdraw(commit_id), Some(7));
        assert_eq!(bindings.withdraw(commit_id), None, "重复撤回幂等");
        assert!(
            !bindings.bind(commit_id, 8),
            "撤回后旧 ACK/重连回放不得重新绑定神经记忆"
        );
        bindings.clear();
        assert!(!bindings.bind(commit_id, 9), "清理缓冲也不解除墓碑");
        assert!(bindings.is_empty());
    }
    #[test]
    fn explicit_pick_is_strong_and_default_top1_is_weak() {
        let _serial = export_serial();
        // 主动点选:强证据。
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        assert_eq!(
            coordinator
                .acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW)
                .applied,
            1
        );
        let confirmed = coordinator.take_confirmed_learning();
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].grade, ConfirmationGrade::ExplicitPick);
        assert!(confirmed[0].grade.is_strong());

        // 默认自动首选:弱证据,单次绝不晋升。
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni");
        let events = engine.process(Key::Space);
        let commits: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                lueying_core::Event::Commit(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        let mut reply = Reply {
            commits,
            ..Reply::default()
        };
        coordinator.bind_reply(&mut engine, 0, &mut reply, NOW);
        assert_eq!(
            coordinator
                .acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW)
                .applied,
            1
        );
        let confirmed = coordinator.take_confirmed_learning();
        assert_eq!(confirmed.len(), 1);
        assert_eq!(confirmed[0].grade, ConfirmationGrade::DefaultTop1);
        assert!(!confirmed[0].grade.is_strong());
        assert_eq!(confirmed[0].grade.required_sessions(), 2);
    }

    #[test]
    fn a_partial_write_proof_never_promotes_learning_until_a_full_ack_arrives() {
        let _serial = export_serial();
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        let before = snapshot(&engine);

        // 部分写回:证明不了完整意图,绝不与 Applied 走同一学习分支。
        let totals = coordinator.acknowledge(
            &mut engine,
            &ack(&reply, WireWriteProof::AppliedPartial),
            0,
            NOW,
        );
        assert_eq!(totals.applied, 0, "部分写回不得晋升学习");
        assert_eq!(totals.partial_unproven, 1);
        assert_eq!(totals.discarded, 0, "部分写回不等于失败:批次留待重验");
        assert_eq!(snapshot(&engine), before, "模糊部分一律不学");
        assert!(coordinator.take_confirmed_learning().is_empty());
        assert_eq!(coordinator.awaiting_reverify(), 1);

        // 同一批次后续拿到完整 Applied 才完成确认;共享词库仍零变化。
        let totals =
            coordinator.acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW);
        assert_eq!(totals.applied, 1);
        assert_eq!(totals.partial_unproven, 0);
        assert_eq!(coordinator.awaiting_reverify(), 0);
        assert_eq!(snapshot(&engine), before, "生产 ACK 不写共享词库");
        assert_eq!(
            coordinator.take_confirmed_learning().len(),
            1,
            "强确认事件恰一"
        );
    }

    #[test]
    fn production_mode_confirms_without_touching_shared_learning() {
        let _serial = export_serial();
        use std::sync::{Arc as StdArc, RwLock};

        let user = StdArc::new(RwLock::new(lueying_core::UserDict::new()));
        let mut engine = Engine::new(StdArc::new(Dictionary::builtin()), Config::default())
            .with_user(StdArc::clone(&user));
        CommitCoordinator::defer_learning(&mut engine);
        let mut coordinator = CommitCoordinator::new(SESSION, INCARNATION, 5);
        let before_revision = user.read().unwrap().revision();

        // 默认首选(空格上屏)是自动证据:只产生确认事件,不写共享词频。
        type_into(&mut engine, "ni");
        let events = engine.process(Key::Space);
        let commits: Vec<String> = events
            .iter()
            .filter_map(|event| match event {
                lueying_core::Event::Commit(text) => Some(text.clone()),
                _ => None,
            })
            .collect();
        let mut reply = Reply {
            commits,
            ..Reply::default()
        };
        coordinator.bind_reply(&mut engine, 0, &mut reply, NOW);
        assert_eq!(
            coordinator
                .acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW)
                .applied,
            1
        );
        {
            let dict = user.read().unwrap_or_else(|p| p.into_inner());
            assert_eq!(dict.revision(), before_revision, "自动首选不得写共享词库");
            assert!(dict.export().is_empty(), "明文导出必须零字节");
            assert!(
                dict.export_everything().is_empty(),
                "生产模式不向共享词库应用任何输入衍生增量"
            );
            assert_eq!(dict.origin_summary().auto, 0, "共享词库不登记自动来源");
        }
        let auto = coordinator.take_confirmed_learning();
        assert_eq!(auto.len(), 1);
        assert_eq!(auto[0].grade, ConfirmationGrade::DefaultTop1);
        assert!(!auto[0].grade.is_strong());

        // 显式点选只提高事件证据等级:共享 manual 仍零变化。
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        assert_eq!(
            coordinator
                .acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW)
                .applied,
            1
        );
        let explicit = coordinator.take_confirmed_learning();
        assert_eq!(explicit.len(), 1, "强确认事件恰一");
        assert_eq!(explicit[0].grade, ConfirmationGrade::ExplicitPick);
        assert!(explicit[0].grade.is_strong());
        let dict = user.read().unwrap_or_else(|p| p.into_inner());
        assert_eq!(dict.revision(), before_revision, "显式选词不得写共享词库");
        assert!(dict.export().is_empty(), "共享 manual 保持零字节");
    }

    #[test]
    fn production_withdrawal_leaves_manual_bytes_and_revision_unchanged() {
        let _serial = export_serial();
        use std::sync::{Arc as StdArc, RwLock};

        let user = StdArc::new(RwLock::new(lueying_core::UserDict::new()));
        // 显式管理维护写入的 manual:撤回不能动它。
        user.write().unwrap().learn("ni", "你");
        let mut engine = Engine::new(StdArc::new(Dictionary::builtin()), Config::default())
            .with_user(StdArc::clone(&user));
        CommitCoordinator::defer_learning(&mut engine);
        let mut coordinator = CommitCoordinator::new(SESSION, INCARNATION, 5);
        let (before_revision, before_bytes) = {
            let dict = user.read().unwrap();
            (dict.revision(), dict.export())
        };

        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        let id = commit_id(reply.commit_parts[0].commit_id);
        assert_eq!(
            coordinator
                .acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW)
                .applied,
            1
        );
        assert!(
            engine
                .withdraw_commit(id, WithdrawCause::HostUndo)
                .is_some_and(|transition| transition.state == CommitState::Revoked)
        );
        let dict = user.read().unwrap();
        assert_eq!(dict.revision(), before_revision, "撤回不得推进 revision");
        assert_eq!(dict.export(), before_bytes, "撤回不得改 manual 字节");
    }

    #[test]
    fn duplicate_confirmed_retry_is_never_delivered_twice() {
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        assert_eq!(
            coordinator
                .acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW)
                .applied,
            1
        );
        let confirmed = coordinator.take_confirmed_learning();
        assert_eq!(confirmed.len(), 1);
        // 同一提交的确认重试必须幂等。
        coordinator.note_confirmed(confirmed[0].intent.clone());
        assert!(coordinator.take_confirmed_learning().is_empty());
        assert_eq!(coordinator.duplicate_confirmations(), 1);
    }

    #[test]
    fn a_revocation_purges_a_pending_confirmed_intent() {
        let (mut engine, mut coordinator) = setup();
        type_into(&mut engine, "ni");
        let index = engine
            .candidates_detailed()
            .iter()
            .position(|cand| cand.text == "你")
            .expect("候选");
        let reply = bound_reply(&mut engine, &mut coordinator, "", index);
        assert_eq!(
            coordinator
                .acknowledge(&mut engine, &ack(&reply, WireWriteProof::Applied), 0, NOW)
                .applied,
            1
        );
        let id = commit_id(reply.commit_parts[0].commit_id);
        // 短时撤回/撤销在取走之前到达:绝不能再交给长期记忆。
        coordinator.note_revocation(id);
        assert!(coordinator.take_confirmed_learning().is_empty());
        assert_eq!(coordinator.take_revocations(), vec![id]);
    }
}
