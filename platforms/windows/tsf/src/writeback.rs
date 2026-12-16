//! 写回证明归集:把一次真实 `DoEditSession` 的物理写入结果,精确映射成
//! 每个提交片段一条 [`WireWriteProof`]。
//!
//! 这一层是纯状态机,不依赖 Win32,Linux 上可以直接单测。编辑会话只在内存里
//! 记录结果;真正的 `CommitAck` 由调用方离开编辑锁后经 [`crate::client::Client`]
//! 异步发送,禁止在 TSF 编辑锁内同步往返 Server。
//!
//! 规格 4.8 的铁律:
//!
//! * 正文 `SetText` 成功后,后续 preedit 更新失败不得把正文标成 `Failed`;
//! * `SetText` 成功但 `EndComposition` 失败标为 `EndCompositionFailed`;
//! * 部分写入或范围不确定标为 `Ambiguous`;
//! * 每个能精确映射的 `commit_id` 恰好产出一条确认。

use lueying_protocol::{CommitAckBatch, CommitBatchMeta, CommitPart, WireWriteProof};

/// 一次编辑会话实际走到了哪一步。只描述物理写回,不携带任何正文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) enum WriteExecution {
    /// 正文与后续内联文本都写入成功。
    Complete,
    /// 正文写入成功,但随后的 preedit 更新失败;正文仍然是已写入。
    BodyAppliedPreeditFailed,
    /// 正文写入成功,但 `EndComposition` 失败;暂不晋升学习。
    EndCompositionFailed,
    /// 同批整体成功,但只有前 `exact` 个片段能精确映射。
    /// 当前物理写入是整段拼接,保留这个状态供映射不完整时使用。
    #[allow(dead_code)]
    AppliedPartial { exact: usize },
    /// 正文写入失败。
    Failed,
    /// 编辑会话被取消或上下文已断开。
    Cancelled,
    /// 实际写入范围不确定,或文本可能被宿主改写。
    Ambiguous,
    /// 旧上下文或过期 guard,证明失效。
    Stale,
}

impl WriteExecution {
    /// 单个片段对应的证明。`exact` 只用于 `AppliedPartial` 的精确映射范围。
    fn proof(self, index: usize) -> WireWriteProof {
        match self {
            Self::Complete | Self::BodyAppliedPreeditFailed => WireWriteProof::Applied,
            Self::EndCompositionFailed => WireWriteProof::EndCompositionFailed,
            Self::AppliedPartial { exact } => {
                if index < exact {
                    WireWriteProof::AppliedPartial
                } else {
                    WireWriteProof::Ambiguous
                }
            }
            Self::Failed => WireWriteProof::Failed,
            Self::Cancelled => WireWriteProof::Cancelled,
            Self::Ambiguous => WireWriteProof::Ambiguous,
            Self::Stale => WireWriteProof::Stale,
        }
    }
}

/// 生成一批写回证明。没有批次身份或没有可确认片段时返回 `None`。
///
/// 未分配身份的片段(没有对应学习意图)直接跳过;重复的 `commit_id` 只保留
/// 第一次,保证每个提交恰好确认一次。
pub(crate) fn ack_batch(
    meta: Option<CommitBatchMeta>,
    parts: &[CommitPart],
    execution: WriteExecution,
) -> Option<CommitAckBatch> {
    let meta = meta?;
    let mut outcomes = Vec::with_capacity(parts.len());
    let mut seen = Vec::with_capacity(parts.len());
    let mut index = 0;
    for part in parts {
        if !part.commit_id.is_assigned() {
            continue;
        }
        if seen.contains(&part.commit_id) {
            continue;
        }
        seen.push(part.commit_id);
        outcomes.push((part.commit_id, execution.proof(index)));
        index += 1;
    }
    if outcomes.is_empty() {
        return None;
    }
    Some(CommitAckBatch {
        session: meta.session,
        incarnation: meta.incarnation,
        focus_epoch: meta.focus_epoch,
        batch_id: meta.batch_id,
        outcomes,
    })
}

/// 一份应答里可确认的片段数(只用于零正文日志)。
pub(crate) fn assigned_count(parts: &[CommitPart]) -> usize {
    parts
        .iter()
        .filter(|part| part.commit_id.is_assigned())
        .count()
}

#[cfg(test)]
mod tests {
    use lueying_protocol::{CommitBatchMeta, CommitPart, WireCommitId, WireWriteProof};

    use super::*;

    const META: CommitBatchMeta = CommitBatchMeta {
        session: 11,
        incarnation: 3,
        focus_epoch: 5,
        batch_id: 9,
    };

    fn part(instance: u64, counter: u64, text: &str, ordinal: u32) -> CommitPart {
        CommitPart::new(WireCommitId { instance, counter }, text, ordinal)
    }

    fn batch(execution: WriteExecution, parts: &[CommitPart]) -> CommitAckBatch {
        ack_batch(Some(META), parts, execution).expect("应生成确认批次")
    }

    /// 每个可确认片段恰好出现一次,顺序与片段一致。
    fn assert_once(batch: &CommitAckBatch, expected: &[WireCommitId]) {
        assert_eq!(batch.outcomes.len(), expected.len(), "确认数必须等于片段数");
        for (index, (id, _)) in batch.outcomes.iter().enumerate() {
            assert_eq!(*id, expected[index], "第 {index} 段身份错位");
            assert_eq!(
                batch
                    .outcomes
                    .iter()
                    .filter(|(other, _)| other == id)
                    .count(),
                1,
                "同一 commit_id 只能确认一次"
            );
        }
    }

    #[test]
    fn a_normal_key_write_confirms_every_segment_once() {
        let parts = [part(1, 1, "你", 0), part(1, 2, "好", 1)];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_once(&batch, &[parts[0].commit_id, parts[1].commit_id]);
        assert!(
            batch
                .outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Applied)
        );
        assert_eq!(batch.session, META.session);
        assert_eq!(batch.incarnation, META.incarnation);
        assert_eq!(batch.focus_epoch, META.focus_epoch);
        assert_eq!(batch.batch_id, META.batch_id);
    }

    #[test]
    fn a_candidate_pick_or_pending_reply_uses_the_same_mapping() {
        // 候选面板点选与待取回复最终都走同一份 Reply.commit_parts。
        let parts = [
            part(2, 10, "甲", 0),
            part(2, 11, "乙", 1),
            part(2, 12, "丙", 2),
        ];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_once(
            &batch,
            &[parts[0].commit_id, parts[1].commit_id, parts[2].commit_id],
        );
    }

    #[test]
    fn a_poll_commit_with_an_expired_guard_still_acknowledges_written_text() {
        // 过期 guard 只让 preedit 失效;已经取走的 commit 仍写进了文档。
        let parts = [part(3, 20, "天", 0)];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_eq!(
            batch.outcomes,
            [(parts[0].commit_id, WireWriteProof::Applied)]
        );
    }

    #[test]
    fn a_partial_commit_with_new_preedit_keeps_the_body_applied_when_preedit_fails() {
        // 正文 SetText 成功,随后新建 preedit 失败:正文绝不能变成 Failed。
        let parts = [part(4, 30, "气", 0)];
        let batch = batch(WriteExecution::BodyAppliedPreeditFailed, &parts);
        assert_eq!(batch.outcomes[0].1, WireWriteProof::Applied);
        assert_ne!(batch.outcomes[0].1, WireWriteProof::Failed);
        assert_ne!(batch.outcomes[0].1, WireWriteProof::Ambiguous);
    }

    #[test]
    fn a_focus_loss_settle_confirms_the_committed_text() {
        // 失焦落定只写 commit、不碰新输入框组句;写完就是 Applied。
        let parts = [part(5, 40, "走", 0)];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_eq!(
            batch.outcomes,
            [(parts[0].commit_id, WireWriteProof::Applied)]
        );
    }

    #[test]
    fn an_old_context_is_stale_and_never_applies_learning() {
        let parts = [part(6, 50, "旧", 0), part(6, 51, "窗", 1)];
        let batch = batch(WriteExecution::Stale, &parts);
        assert!(
            batch
                .outcomes
                .iter()
                .all(|(_, proof)| *proof == WireWriteProof::Stale)
        );
    }

    #[test]
    fn request_failure_execution_failure_and_cancel_are_explicit() {
        let parts = [part(7, 60, "字", 0)];
        for (execution, expected) in [
            (WriteExecution::Failed, WireWriteProof::Failed),
            (WriteExecution::Cancelled, WireWriteProof::Cancelled),
            (WriteExecution::Ambiguous, WireWriteProof::Ambiguous),
            (
                WriteExecution::EndCompositionFailed,
                WireWriteProof::EndCompositionFailed,
            ),
        ] {
            let batch = batch(execution, &parts);
            assert_eq!(batch.outcomes[0].1, expected, "{execution:?}");
        }
    }

    #[test]
    fn partial_mapping_marks_only_the_exact_prefix_as_applied_partial() {
        let parts = [
            part(8, 70, "一", 0),
            part(8, 71, "二", 1),
            part(8, 72, "三", 2),
        ];
        let batch = batch(WriteExecution::AppliedPartial { exact: 2 }, &parts);
        assert_eq!(batch.outcomes[0].1, WireWriteProof::AppliedPartial);
        assert_eq!(batch.outcomes[1].1, WireWriteProof::AppliedPartial);
        assert_eq!(batch.outcomes[2].1, WireWriteProof::Ambiguous);
    }

    #[test]
    fn unassigned_or_missing_parts_produce_no_ack() {
        let unassigned = [CommitPart::unassigned("字", 0)];
        assert!(ack_batch(Some(META), &unassigned, WriteExecution::Complete).is_none());
        assert!(ack_batch(None, &[], WriteExecution::Complete).is_none());
        let assigned = [part(9, 80, "字", 0)];
        assert!(ack_batch(None, &assigned, WriteExecution::Complete).is_none());
        assert_eq!(assigned_count(&unassigned), 0);
        assert_eq!(assigned_count(&assigned), 1);
    }

    #[test]
    fn duplicate_ids_are_deduped_so_a_commit_is_confirmed_exactly_once() {
        let parts = [
            part(10, 90, "同", 0),
            part(10, 90, "同", 1),
            part(10, 91, "异", 2),
        ];
        let batch = batch(WriteExecution::Complete, &parts);
        assert_eq!(batch.outcomes.len(), 2);
        assert_eq!(batch.outcomes[0].0, parts[0].commit_id);
        assert_eq!(batch.outcomes[1].0, parts[2].commit_id);
    }
}
