//! 幂等提交事务账本。
//!
//! 账本只保存身份、状态与证明,不保存偏好词库本身。调用方(`lueying-core`)
//! 用 [`CommitLedger::acknowledge`] 的返回值决定是否执行学习增量:
//!
//! * 只有 `Proposed → Applied` 的**第一次**确认返回
//!   [`TransitionOutcome::Applied`](crate::transaction::TransitionOutcome::Applied),
//!   调用方据此把增量恰好执行一次。
//! * 重复 ACK、重复 discard、重复 withdraw、乱序 ACK 都幂等,不会回到
//!   `Applied`。
//! * 过期与隐私代次失配会在 `acknowledge` 内部落成 `Discarded`,即使调用方
//!   没有先跑 [`CommitLedger::expire_before`] 也不会把旧增量写进词库。
//!
//! 账本不主动删除终态记录:重连后重放的旧 ACK 必须能被识别为「已处理」,
//! 而不是「未知提交」再次生效。记录只含固定大小的标量,长期运行也不会因为
//! 正文或增量体积膨胀。

use std::collections::BTreeMap;

use crate::event::{
    CommitId, CommitState, CompositionId, DiscardReason, WithdrawCause, WriteProof,
};

/// 登记一次提交所需的最小元数据。
///
/// `expires_at` 是绝对秒;`None` 表示不自动过期(测试或显式长事务)。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommitSpec {
    pub commit_id: CommitId,
    pub composition_id: CompositionId,
    pub ordinal: u64,
    pub privacy_generation: u64,
    pub prepared_at: u64,
    pub expires_at: Option<u64>,
}

impl CommitSpec {
    /// 是否已过确认窗口。
    pub const fn is_expired_at(&self, now: u64) -> bool {
        match self.expires_at {
            Some(deadline) => now >= deadline,
            None => false,
        }
    }
}

/// 账本里的一条提交记录。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PendingCommit {
    spec: CommitSpec,
    state: CommitState,
    proof: Option<WriteProof>,
    resolved_at: Option<u64>,
}

impl PendingCommit {
    pub const fn spec(&self) -> &CommitSpec {
        &self.spec
    }

    pub const fn commit_id(&self) -> CommitId {
        self.spec.commit_id
    }

    pub const fn composition_id(&self) -> CompositionId {
        self.spec.composition_id
    }

    pub const fn ordinal(&self) -> u64 {
        self.spec.ordinal
    }

    pub const fn state(&self) -> CommitState {
        self.state
    }

    /// 宿主给出的写回证明;未确认时为 `None`。
    pub const fn proof(&self) -> Option<WriteProof> {
        self.proof
    }

    /// 由 ACK 或过期清理落定的时刻;丢弃与撤回不在这里记录时间。
    pub const fn resolved_at(&self) -> Option<u64> {
        self.resolved_at
    }

    /// 是否仍在等待确认。
    pub const fn is_pending(&self) -> bool {
        self.state.is_proposed()
    }
}

/// 一次状态迁移的结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct CommitTransition {
    pub commit_id: CommitId,
    pub previous: CommitState,
    pub state: CommitState,
    pub outcome: TransitionOutcome,
}

impl CommitTransition {
    /// 调用方现在是否应当执行学习增量。
    pub const fn applies_learning(&self) -> bool {
        matches!(self.outcome, TransitionOutcome::Applied)
    }

    /// 这次确认是否算「已生效」(首次或重复 ACK)。
    pub const fn is_applied(&self) -> bool {
        matches!(
            self.outcome,
            TransitionOutcome::Applied | TransitionOutcome::AlreadyApplied
        )
    }

    /// 提交是否已确定不会再生效。
    pub const fn is_discarded(&self) -> bool {
        matches!(
            self.outcome,
            TransitionOutcome::Discarded(_) | TransitionOutcome::AlreadyDiscarded
        )
    }
}

/// 状态迁移的详细结果。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TransitionOutcome {
    /// 首次确认成功:执行学习增量。
    Applied,
    /// 重复确认:增量已经执行过,不得再执行。
    AlreadyApplied,
    /// 本次操作丢弃了提案(失败/取消/过期/隐私/歧义)。
    Discarded(DiscardReason),
    /// 重复丢弃:保持原来的丢弃状态。
    AlreadyDiscarded,
    /// 本次操作撤回了提交(可能已生效,也可能尚未生效)。
    Revoked(WithdrawCause),
    /// 重复撤回。
    AlreadyRevoked,
    /// 当前状态不允许这个操作;状态保持不变。
    InvalidState,
}

impl TransitionOutcome {
    /// 只有首次确认才要求执行学习增量。
    pub const fn applies_learning(self) -> bool {
        matches!(self, Self::Applied)
    }

    /// 是否已经生效过(含本次)。
    pub const fn is_applied(self) -> bool {
        matches!(self, Self::Applied | Self::AlreadyApplied)
    }
}

/// 提交事务账本。所有操作按 [`CommitId`] 幂等。
#[derive(Clone, Debug, Default)]
pub struct CommitLedger {
    records: BTreeMap<CommitId, PendingCommit>,
    privacy_generation: u64,
}

impl CommitLedger {
    pub fn new() -> Self {
        Self::default()
    }

    /// 当前账本认可的隐私代次。
    pub const fn privacy_generation(&self) -> u64 {
        self.privacy_generation
    }

    /// 登记一次提交。同一个 `commit_id` 重复登记时保持原记录,不重置状态。
    pub fn prepare(&mut self, spec: CommitSpec) -> PendingCommit {
        if let Some(record) = self.records.get(&spec.commit_id) {
            return record.clone();
        }
        let record = PendingCommit {
            spec,
            state: CommitState::Proposed,
            proof: None,
            resolved_at: None,
        };
        self.records.insert(spec.commit_id, record.clone());
        record
    }

    /// 查询一条记录。
    pub fn get(&self, commit_id: CommitId) -> Option<&PendingCommit> {
        self.records.get(&commit_id)
    }

    /// 查询一次提交的当前状态。
    pub fn state(&self, commit_id: CommitId) -> Option<CommitState> {
        self.records.get(&commit_id).map(PendingCommit::state)
    }

    /// 仍在等待确认的提交,按身份排序。
    pub fn pending_ids(&self) -> Vec<CommitId> {
        self.records
            .values()
            .filter(|record| record.is_pending())
            .map(PendingCommit::commit_id)
            .collect()
    }

    /// 仍在等待确认的提交数。
    pub fn pending_len(&self) -> usize {
        self.records
            .values()
            .filter(|record| record.is_pending())
            .count()
    }

    /// 账本里全部记录数(包含终态记录,用于诊断)。
    pub fn len(&self) -> usize {
        self.records.len()
    }

    pub fn is_empty(&self) -> bool {
        self.records.is_empty()
    }

    /// 宿主确认写回。
    ///
    /// `current_privacy_generation` 由调用方传入当前有效代次;记录里的代次
    /// 与之不符(或早于账本代次)时,提案直接转为 `Discarded(PrivacyChanged)`。
    /// 过期提案同理转为 `Discarded(Expired)`,即使调用方没有先清理。
    pub fn acknowledge(
        &mut self,
        commit_id: CommitId,
        proof: WriteProof,
        now: u64,
        current_privacy_generation: u64,
    ) -> Option<CommitTransition> {
        let record = self.records.get_mut(&commit_id)?;
        let previous = record.state;
        match previous {
            CommitState::Proposed => {
                if record.spec.is_expired_at(now) {
                    record.state = CommitState::Discarded;
                    record.resolved_at = Some(now);
                    return Some(CommitTransition {
                        commit_id,
                        previous,
                        state: record.state,
                        outcome: TransitionOutcome::Discarded(DiscardReason::Expired),
                    });
                }
                if record.spec.privacy_generation != current_privacy_generation
                    || record.spec.privacy_generation < self.privacy_generation
                {
                    record.state = CommitState::Discarded;
                    record.resolved_at = Some(now);
                    return Some(CommitTransition {
                        commit_id,
                        previous,
                        state: record.state,
                        outcome: TransitionOutcome::Discarded(DiscardReason::PrivacyChanged),
                    });
                }
                record.state = CommitState::Applied;
                record.proof = Some(proof);
                record.resolved_at = Some(now);
                Some(CommitTransition {
                    commit_id,
                    previous,
                    state: record.state,
                    outcome: TransitionOutcome::Applied,
                })
            }
            CommitState::Applied
            | CommitState::Provisional
            | CommitState::Stable
            | CommitState::Consolidated => Some(CommitTransition {
                commit_id,
                previous,
                state: previous,
                outcome: TransitionOutcome::AlreadyApplied,
            }),
            CommitState::Discarded => Some(CommitTransition {
                commit_id,
                previous,
                state: previous,
                outcome: TransitionOutcome::AlreadyDiscarded,
            }),
            CommitState::Revoked => Some(CommitTransition {
                commit_id,
                previous,
                state: previous,
                outcome: TransitionOutcome::InvalidState,
            }),
        }
    }

    /// 丢弃一个尚未生效的提案。已生效的提交只能用 [`Self::withdraw`] 撤回。
    pub fn discard(
        &mut self,
        commit_id: CommitId,
        reason: DiscardReason,
    ) -> Option<CommitTransition> {
        let record = self.records.get_mut(&commit_id)?;
        let previous = record.state;
        match previous {
            CommitState::Proposed => {
                record.state = CommitState::Discarded;
                Some(CommitTransition {
                    commit_id,
                    previous,
                    state: record.state,
                    outcome: TransitionOutcome::Discarded(reason),
                })
            }
            CommitState::Discarded => Some(CommitTransition {
                commit_id,
                previous,
                state: previous,
                outcome: TransitionOutcome::AlreadyDiscarded,
            }),
            CommitState::Revoked
            | CommitState::Applied
            | CommitState::Provisional
            | CommitState::Stable
            | CommitState::Consolidated => Some(CommitTransition {
                commit_id,
                previous,
                state: previous,
                outcome: TransitionOutcome::InvalidState,
            }),
        }
    }

    /// 撤回一个提交。尚未生效的提案直接转为 `Revoked`,不需要撤销派生结果;
    /// 已生效的提交转为 `Revoked`,由贡献账本(T06)负责撤销派生结果。
    pub fn withdraw(
        &mut self,
        commit_id: CommitId,
        cause: WithdrawCause,
    ) -> Option<CommitTransition> {
        let record = self.records.get_mut(&commit_id)?;
        let previous = record.state;
        match previous {
            CommitState::Proposed
            | CommitState::Applied
            | CommitState::Provisional
            | CommitState::Stable
            | CommitState::Consolidated => {
                record.state = CommitState::Revoked;
                Some(CommitTransition {
                    commit_id,
                    previous,
                    state: record.state,
                    outcome: TransitionOutcome::Revoked(cause),
                })
            }
            CommitState::Revoked => Some(CommitTransition {
                commit_id,
                previous,
                state: previous,
                outcome: TransitionOutcome::AlreadyRevoked,
            }),
            CommitState::Discarded => Some(CommitTransition {
                commit_id,
                previous,
                state: previous,
                outcome: TransitionOutcome::InvalidState,
            }),
        }
    }

    /// 丢弃所有在 `now` 之前到期的提案;重复调用返回空列表。
    pub fn expire_before(&mut self, now: u64) -> Vec<CommitTransition> {
        let expired: Vec<CommitId> = self
            .records
            .values()
            .filter(|record| record.is_pending() && record.spec.is_expired_at(now))
            .map(PendingCommit::commit_id)
            .collect();
        let mut transitions = Vec::with_capacity(expired.len());
        for commit_id in expired {
            let Some(record) = self.records.get_mut(&commit_id) else {
                continue;
            };
            let previous = record.state;
            record.state = CommitState::Discarded;
            record.resolved_at = Some(now);
            transitions.push(CommitTransition {
                commit_id,
                previous,
                state: record.state,
                outcome: TransitionOutcome::Discarded(DiscardReason::Expired),
            });
        }
        transitions
    }

    /// 隐私代次推进:丢弃所有旧代次、尚未确认的提案。
    ///
    /// 代次只增不减;传入旧代次不会把账本时钟拨回去,但会清理早于当前账本
    /// 代次的待确认记录。重复调用同一代次不产生新的迁移。
    ///
    /// 已经生效的提交不在这里追溯撤回:进入密码框之类的隐私切换不应抹掉过去
    /// 的正常学习,精确撤回与贡献账本由 T06 处理。
    pub fn revoke_privacy_generation(&mut self, generation: u64) -> Vec<CommitTransition> {
        self.privacy_generation = self.privacy_generation.max(generation);
        let stale: Vec<CommitId> = self
            .records
            .values()
            .filter(|record| {
                record.is_pending() && record.spec.privacy_generation < self.privacy_generation
            })
            .map(PendingCommit::commit_id)
            .collect();
        let mut transitions = Vec::with_capacity(stale.len());
        for commit_id in stale {
            let Some(record) = self.records.get_mut(&commit_id) else {
                continue;
            };
            let previous = record.state;
            record.state = CommitState::Discarded;
            transitions.push(CommitTransition {
                commit_id,
                previous,
                state: record.state,
                outcome: TransitionOutcome::Discarded(DiscardReason::PrivacyChanged),
            });
        }
        transitions
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::IdentitySource;

    const GENERATION: u64 = 0;

    fn spec(ids: &mut IdentitySource, composition: CompositionId, ordinal: u64) -> CommitSpec {
        CommitSpec {
            commit_id: ids.next_commit(),
            composition_id: composition,
            ordinal,
            privacy_generation: GENERATION,
            prepared_at: 100,
            expires_at: Some(1_000),
        }
    }

    fn ledger_with_one() -> (CommitLedger, CommitId) {
        let mut ids = IdentitySource::with_instance(1);
        let mut ledger = CommitLedger::new();
        let composition = ids.next_composition();
        let prepared = ledger.prepare(spec(&mut ids, composition, 1));
        (ledger, prepared.commit_id())
    }

    #[test]
    fn first_acknowledge_applies_and_repeats_are_idempotent() {
        let (mut ledger, id) = ledger_with_one();
        let first = ledger
            .acknowledge(id, WriteProof::HostAck, 110, GENERATION)
            .unwrap();
        assert_eq!(first.previous, CommitState::Proposed);
        assert_eq!(first.state, CommitState::Applied);
        assert_eq!(first.outcome, TransitionOutcome::Applied);
        assert!(first.applies_learning());

        for _ in 0..3 {
            let repeated = ledger
                .acknowledge(id, WriteProof::HostAck, 120, GENERATION)
                .unwrap();
            assert_eq!(repeated.state, CommitState::Applied);
            assert_eq!(repeated.outcome, TransitionOutcome::AlreadyApplied);
            assert!(!repeated.applies_learning(), "重复 ACK 不得重复执行学习");
        }
        assert_eq!(ledger.pending_len(), 0);
        assert_eq!(ledger.get(id).unwrap().proof(), Some(WriteProof::HostAck));
        assert_eq!(ledger.get(id).unwrap().resolved_at(), Some(110));
    }

    #[test]
    fn repeated_prepare_does_not_reset_an_applied_commit() {
        let mut ids = IdentitySource::with_instance(1);
        let composition = ids.next_composition();
        let spec = spec(&mut ids, composition, 1);
        let mut ledger = CommitLedger::new();
        ledger.prepare(spec);
        ledger
            .acknowledge(spec.commit_id, WriteProof::HostAck, 110, GENERATION)
            .unwrap();
        let again = ledger.prepare(spec);
        assert_eq!(again.state(), CommitState::Applied);
        assert_eq!(ledger.pending_len(), 0);
    }

    #[test]
    fn discard_is_idempotent_and_never_becomes_applied() {
        let (mut ledger, id) = ledger_with_one();
        let first = ledger.discard(id, DiscardReason::Cancelled).unwrap();
        assert_eq!(
            first.outcome,
            TransitionOutcome::Discarded(DiscardReason::Cancelled)
        );
        assert!(first.is_discarded());
        for _ in 0..2 {
            let repeated = ledger.discard(id, DiscardReason::Cancelled).unwrap();
            assert_eq!(repeated.outcome, TransitionOutcome::AlreadyDiscarded);
            assert_eq!(repeated.state, CommitState::Discarded);
        }
        let ack = ledger
            .acknowledge(id, WriteProof::HostAck, 110, GENERATION)
            .unwrap();
        assert_eq!(ack.state, CommitState::Discarded, "丢弃后 ACK 不得复活");
        assert_eq!(ack.outcome, TransitionOutcome::AlreadyDiscarded);
        assert!(!ack.applies_learning());
    }

    #[test]
    fn withdraw_is_idempotent_and_cannot_be_discarded_afterwards() {
        let (mut ledger, id) = ledger_with_one();
        let first = ledger.withdraw(id, WithdrawCause::Mispick).unwrap();
        assert_eq!(
            first.outcome,
            TransitionOutcome::Revoked(WithdrawCause::Mispick)
        );
        assert_eq!(first.state, CommitState::Revoked);
        for _ in 0..2 {
            let repeated = ledger.withdraw(id, WithdrawCause::Mispick).unwrap();
            assert_eq!(repeated.outcome, TransitionOutcome::AlreadyRevoked);
            assert_eq!(repeated.state, CommitState::Revoked);
        }
        let discard = ledger.discard(id, DiscardReason::Failed).unwrap();
        assert_eq!(discard.outcome, TransitionOutcome::InvalidState);
        assert_eq!(discard.state, CommitState::Revoked);
        let ack = ledger
            .acknowledge(id, WriteProof::HostAck, 110, GENERATION)
            .unwrap();
        assert_eq!(ack.state, CommitState::Revoked, "撤回后 ACK 不得复活");
        assert!(!ack.applies_learning());
    }

    #[test]
    fn withdrawing_an_applied_commit_reports_revoked_without_reapplying() {
        let (mut ledger, id) = ledger_with_one();
        ledger
            .acknowledge(id, WriteProof::HostAck, 110, GENERATION)
            .unwrap();
        let withdrawn = ledger.withdraw(id, WithdrawCause::HostUndo).unwrap();
        assert_eq!(withdrawn.previous, CommitState::Applied);
        assert_eq!(withdrawn.state, CommitState::Revoked);
        assert!(!withdrawn.applies_learning());
        let ack = ledger
            .acknowledge(id, WriteProof::HostAck, 120, GENERATION)
            .unwrap();
        assert_eq!(ack.outcome, TransitionOutcome::InvalidState);
        assert_eq!(ack.state, CommitState::Revoked);
    }

    #[test]
    fn discard_after_apply_is_invalid_and_does_not_hide_the_applied_state() {
        let (mut ledger, id) = ledger_with_one();
        ledger
            .acknowledge(id, WriteProof::HostAck, 110, GENERATION)
            .unwrap();
        let discard = ledger.discard(id, DiscardReason::Failed).unwrap();
        assert_eq!(discard.outcome, TransitionOutcome::InvalidState);
        assert_eq!(
            discard.state,
            CommitState::Applied,
            "已生效只能撤回,不能伪装成未生效"
        );
    }

    #[test]
    fn expiry_is_idempotent_and_late_ack_is_rejected() {
        let (mut ledger, id) = ledger_with_one();
        let expired = ledger.expire_before(1_000);
        assert_eq!(expired.len(), 1);
        assert_eq!(
            expired[0].outcome,
            TransitionOutcome::Discarded(DiscardReason::Expired)
        );
        assert_eq!(expired[0].state, CommitState::Discarded);
        assert!(
            ledger.expire_before(2_000).is_empty(),
            "重复过期清理不产生新迁移"
        );
        let ack = ledger
            .acknowledge(id, WriteProof::HostAck, 2_000, GENERATION)
            .unwrap();
        assert_eq!(ack.outcome, TransitionOutcome::AlreadyDiscarded);
        assert!(!ack.applies_learning());
    }

    #[test]
    fn late_ack_without_an_expiry_sweep_is_discarded_in_place() {
        let (mut ledger, id) = ledger_with_one();
        let ack = ledger
            .acknowledge(id, WriteProof::HostAck, 1_000, GENERATION)
            .unwrap();
        assert_eq!(
            ack.outcome,
            TransitionOutcome::Discarded(DiscardReason::Expired)
        );
        assert_eq!(ack.state, CommitState::Discarded);
        assert!(!ack.applies_learning());
        assert_eq!(ledger.pending_len(), 0);
    }

    #[test]
    fn privacy_generation_mismatch_discards_even_without_a_sweep() {
        let mut ids = IdentitySource::with_instance(2);
        let composition = ids.next_composition();
        let mut ledger = CommitLedger::new();
        let prepared = ledger.prepare(CommitSpec {
            privacy_generation: 3,
            ..spec(&mut ids, composition, 1)
        });
        let ack = ledger
            .acknowledge(prepared.commit_id(), WriteProof::HostAck, 110, 4)
            .unwrap();
        assert_eq!(
            ack.outcome,
            TransitionOutcome::Discarded(DiscardReason::PrivacyChanged)
        );
        assert_eq!(ack.state, CommitState::Discarded);
        assert!(!ack.applies_learning());
    }

    #[test]
    fn privacy_sweep_discards_stale_proposals_without_touching_applied_history() {
        let mut ids = IdentitySource::with_instance(3);
        let composition = ids.next_composition();
        let mut ledger = CommitLedger::new();
        let stale = ledger.prepare(CommitSpec {
            privacy_generation: 0,
            ..spec(&mut ids, composition, 1)
        });
        let applied = ledger.prepare(CommitSpec {
            privacy_generation: 0,
            ..spec(&mut ids, composition, 2)
        });
        ledger
            .acknowledge(applied.commit_id(), WriteProof::HostAck, 110, 0)
            .unwrap();
        let fresh = ledger.prepare(CommitSpec {
            privacy_generation: 1,
            ..spec(&mut ids, composition, 3)
        });

        let transitions = ledger.revoke_privacy_generation(1);
        assert_eq!(transitions.len(), 1);
        assert_eq!(transitions[0].commit_id, stale.commit_id());
        assert_eq!(
            transitions[0].outcome,
            TransitionOutcome::Discarded(DiscardReason::PrivacyChanged)
        );
        assert_eq!(
            ledger.state(stale.commit_id()),
            Some(CommitState::Discarded)
        );
        assert_eq!(
            ledger.state(applied.commit_id()),
            Some(CommitState::Applied),
            "隐私切换不追溯抹掉已生效的历史学习"
        );
        assert_eq!(ledger.state(fresh.commit_id()), Some(CommitState::Proposed));
        assert!(
            ledger.revoke_privacy_generation(1).is_empty(),
            "同一代次重复清理幂等"
        );
        assert_eq!(ledger.privacy_generation(), 1);
    }

    #[test]
    fn out_of_order_acknowledgements_each_apply_exactly_once() {
        let mut ids = IdentitySource::with_instance(4);
        let composition = ids.next_composition();
        let mut ledger = CommitLedger::new();
        let first = ledger.prepare(spec(&mut ids, composition, 1));
        let second = ledger.prepare(spec(&mut ids, composition, 2));

        let later = ledger
            .acknowledge(second.commit_id(), WriteProof::HostAck, 120, GENERATION)
            .unwrap();
        assert_eq!(later.outcome, TransitionOutcome::Applied);
        let earlier = ledger
            .acknowledge(first.commit_id(), WriteProof::HostAck, 130, GENERATION)
            .unwrap();
        assert_eq!(earlier.outcome, TransitionOutcome::Applied);
        assert_eq!(ledger.pending_len(), 0);

        let replay = ledger
            .acknowledge(second.commit_id(), WriteProof::HostAck, 140, GENERATION)
            .unwrap();
        assert_eq!(replay.outcome, TransitionOutcome::AlreadyApplied);
        assert!(!replay.applies_learning());
    }

    #[test]
    fn unknown_commit_is_ignored_without_a_transition() {
        let mut ledger = CommitLedger::new();
        let unknown = CommitId {
            instance: 99,
            counter: 1,
        };
        assert!(
            ledger
                .acknowledge(unknown, WriteProof::HostAck, 1, GENERATION)
                .is_none()
        );
        assert!(ledger.discard(unknown, DiscardReason::Failed).is_none());
        assert!(ledger.withdraw(unknown, WithdrawCause::Mispick).is_none());
        assert_eq!(ledger.state(unknown), None);
        assert!(ledger.is_empty());
    }

    #[test]
    fn pending_ids_only_include_unresolved_commits() {
        let mut ids = IdentitySource::with_instance(5);
        let composition = ids.next_composition();
        let mut ledger = CommitLedger::new();
        let first = ledger.prepare(spec(&mut ids, composition, 1));
        let second = ledger.prepare(spec(&mut ids, composition, 2));
        ledger
            .discard(first.commit_id(), DiscardReason::Cancelled)
            .unwrap();
        assert_eq!(ledger.pending_ids(), vec![second.commit_id()]);
        assert_eq!(ledger.pending_len(), 1);
    }
}
