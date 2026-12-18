//! 用词典里跨上屏边界的整词,校验下一段读法;同时维护提交归属链与
//! 派生贡献账本,让退格/撤回能精确撤销这一次提交的全部学习结果。

use std::collections::HashMap;

use lueying_dict::{Dictionary, syllables};
use lueying_memory::event::{CommitId, WithdrawCause};
use lueying_memory::provenance::{
    ChainBreak, CommitAnchor as ProvenanceAnchor, Contribution, Deletion, WithdrawScope,
};

use crate::Candidate;
use crate::Engine;
use crate::commit_intent::{
    CommitExecutionMode, CommitIntent, LearningAction, apply_learning_delta_with_source,
};

pub(crate) struct CommitAnchor {
    word: String,
    display: Option<String>,
    key: String,
}

impl CommitAnchor {
    pub(crate) fn new(cand: &Candidate, word: &str) -> Option<Self> {
        let key = cand.learn_key.as_deref()?;
        // 单字容易偶然拼出许多词,不作为封住首位的锚点。
        if word.chars().count() < 2 || !key.split('\'').all(syllables::is_syllable) {
            return None;
        }
        Some(Self {
            word: word.to_string(),
            display: (cand.text != word).then(|| cand.text.clone()),
            key: key.to_string(),
        })
    }

    pub(crate) fn word(&self) -> &str {
        &self.word
    }

    pub(crate) fn matches_tail(&self, text: &str) -> bool {
        text.ends_with(&self.word)
            || self
                .display
                .as_deref()
                .is_some_and(|word| text.ends_with(word))
    }

    pub(crate) fn promote_attested(&self, dict: &Dictionary, cands: &mut [Candidate]) {
        let Some(leader) = cands.first() else {
            return;
        };
        if leader.learned_enough() {
            return;
        }
        let mut prefix = self.key.clone();
        prefix.push('\'');
        if !dict.has_key_prefix(&prefix) {
            return;
        }
        // 同音候选共用一次查词;必须同时对上提交的文字与两段拼音。
        let mut by_reading = HashMap::new();
        let mut found: Option<usize> = None;
        for (index, cand) in cands.iter().enumerate() {
            if !cand.full
                || !cand.exact
                || cand.rejected
                || cand.completion
                || cand.no_learn
                || cand.quick
            {
                continue;
            }
            let Some(key) = cand.learn_key.as_deref() else {
                continue;
            };
            let entries = by_reading.entry(key).or_insert_with(|| {
                let mut joined = prefix.clone();
                joined.push_str(key);
                dict.lookup_exact(&joined)
            });
            if entries
                .iter()
                .any(|e| e.freq > 0 && e.word.strip_prefix(&self.word) == Some(cand.text.as_str()))
            {
                if let Some(other) = found {
                    if cands[other].text != cand.text {
                        // 两个候选都能接成整词,交给原排序决定。
                        return;
                    }
                } else {
                    found = Some(index);
                }
            }
        }
        drop(by_reading);
        if let Some(index) = found {
            cands[..=index].rotate_right(1);
            cands[0].attested_context = true;
        }
    }
}

/// 已撤回、待通知神经缓存的提交身份上限。通知只做一次,超出时丢最老的。
const MAX_REVOKED_NOTICES: usize = 32;

impl Engine {
    /// 把一次提交写进连续链。提议阶段与真正生效时都可调用;同一
    /// [`CommitId`] 只接纳一次,不会重复占据锚点。
    pub(crate) fn register_commit_anchor(&mut self, intent: &CommitIntent) {
        let anchor = ProvenanceAnchor::new(
            intent.commit_id,
            intent.composition_id,
            intent.ordinal,
            self.current_commit_scope(),
            &intent.committed_text,
            &intent.canonical_text,
            self.continuity.generation(),
            intent.privacy_generation,
        );
        self.continuity.accept(anchor);
    }

    /// 真正应用一份学习增量,并把它登记的派生贡献与提交锚点写进归属层。
    ///
    /// 学习执行路径与旧行为逐条一致;新增的只是「这次提交产生了什么」的
    /// 内存记录,不会改变任何分数或排序。
    pub(crate) fn apply_intent_learning(&mut self, intent: &CommitIntent) {
        let now = crate::user::now();
        // 生产模式(`DeferredAckExplicitOnly`)只推进确认账、锚点与一条
        // confirmed intent,**不向共享词库应用任何输入衍生增量**:显式点选
        // 只提高事件证据等级,自动首选同样不进共享词频。共享 manual 只能
        // 由显式管理维护(导入/清空/置顶)写入。
        //
        // 兼容回放模式(Immediate/DeferredAck)仍逐条等价旧行为,二者严格
        // 按 `commit_mode` 隔离。
        if self.commit_mode == CommitExecutionMode::DeferredAckExplicitOnly {
            self.register_commit_anchor(intent);
            // 贡献账本登记空集:之后撤回只回收身份,不产生任何逆操作。
            self.provenance.record(
                intent.commit_id,
                self.continuity.generation(),
                intent.privacy_generation,
                now,
                Vec::new(),
            );
            self.last_applied_commit = Some(intent.commit_id);
            return;
        }
        let source = intent.learning_source(self.commit_mode);
        // 负反馈的逆操作要知道执行前该词是否真的有可减的使用/纠正证据,
        // 否则撤回一次「本来就没学过的词」会凭空加分。快照与执行放在
        // 同一把写锁内,避免与其他会话的写入交错。
        let contributions = {
            let mut user = self.user.write().unwrap_or_else(|p| p.into_inner());
            let mut contributions = intent.learning_delta.contributions();
            for (action, contribution) in intent
                .learning_delta
                .actions()
                .iter()
                .zip(contributions.iter_mut())
            {
                match (action, contribution) {
                    (
                        LearningAction::Skip { key, word },
                        Contribution::Skip {
                            restore_uses,
                            restore_correction,
                            ..
                        },
                    ) => {
                        let (uses, corrected, _) =
                            user.negative_state(key, word).unwrap_or((0, 0, None));
                        *restore_uses = uses > 0;
                        *restore_correction = corrected > 0;
                    }
                    (
                        LearningAction::Mispick { key, word },
                        Contribution::Mispick {
                            restore_uses,
                            restore_correction,
                            prior_miss,
                            ..
                        },
                    ) => match user.negative_state(key, word) {
                        Some((uses, corrected, miss)) => {
                            *restore_uses = uses > 0;
                            *restore_correction = corrected > 0;
                            *prior_miss = miss;
                        }
                        None => {
                            *restore_uses = false;
                            *restore_correction = false;
                            *prior_miss = None;
                        }
                    },
                    _ => {}
                }
            }
            apply_learning_delta_with_source(&mut user, &intent.learning_delta, source);
            contributions
        };
        // 立即模式在派发时已登记锚点;延迟模式确认时也要补上。
        self.register_commit_anchor(intent);
        self.provenance.record(
            intent.commit_id,
            self.continuity.generation(),
            intent.privacy_generation,
            now,
            contributions,
        );
        self.last_applied_commit = Some(intent.commit_id);
    }

    /// 主动断链。只阻止跨片段学习与跨片段负反馈,输入本身继续。
    pub(crate) fn break_continuity(&mut self, reason: ChainBreak) {
        self.continuity.break_chain(reason);
    }

    /// 撤回一次已生效提交的派生贡献。
    ///
    /// `Full` 完整删除账本记录并清掉链上锚点;`Partial` 只撤掉整句、跨词
    /// 词序与组合模板贡献,保留仍可证实的完整片段。账本已过精确窗口时
    /// 什么也不改(返回 `Unknown`),绝不生成长期负反馈。
    pub(crate) fn withdraw_derived(
        &mut self,
        commit_id: CommitId,
        cause: WithdrawCause,
        scope: WithdrawScope,
    ) {
        let now = crate::user::now();
        let report =
            self.provenance
                .withdraw(commit_id, cause, now, self.continuity.generation(), scope);
        // 生产模式绝不向共享词库执行逆操作;兼容回放模式保持旧行为。
        if !report.contributions.is_empty()
            && self.commit_mode != CommitExecutionMode::DeferredAckExplicitOnly
        {
            let mut user = self.user.write().unwrap_or_else(|p| p.into_inner());
            user.withdraw_contributions(&report.contributions);
        }
        if scope == WithdrawScope::Full {
            self.continuity.forget(commit_id);
            if self.last_applied_commit == Some(commit_id) {
                self.last_applied_commit = None;
            }
            if self
                .last_pick
                .as_ref()
                .is_some_and(|pick| pick.commit_id == Some(commit_id))
            {
                self.last_pick = None;
            }
        }
        // 词库与神经缓存必须同进同退:即使账本已过窗口,也要通知一次。
        self.note_neural_revocation(commit_id);
    }

    /// 撤回一次提交的事务身份,并同步撤回派生结果。
    ///
    /// 未生效的提案直接作废(没有派生结果);已生效的提交只会在第一次
    /// 进入 `Revoked` 时撤销,重复/旧代次调用幂等。
    pub(crate) fn revoke_commit_state(&mut self, commit_id: CommitId, cause: WithdrawCause) {
        let Some(transition) = self.commits.withdraw(commit_id, cause) else {
            return;
        };
        self.remove_pending_intent(commit_id);
        if matches!(
            transition.outcome,
            lueying_memory::transaction::TransitionOutcome::Revoked(_)
        ) {
            self.withdraw_derived(commit_id, cause, WithdrawScope::Full);
        }
    }

    /// 处理一次宿主删除(退格)的归属判定。
    ///
    /// * 完整删除本 IME 片段:精确撤销该 `CommitId` 的全部派生贡献。
    /// * 部分删除:只撤销整句与跨词词序,保留可证实的完整前缀片段。
    /// * 无锚点/断链/删除越过已知片段:什么都不学,严禁长期负反馈。
    pub(crate) fn handle_host_deletion(&mut self, deleted_utf16: u32) {
        let Deletion::Plan(plan) = self.continuity.apply_deletion(deleted_utf16) else {
            return;
        };
        self.trim_local_context(plan.attributed_utf16);
        for commit_id in plan.complete {
            self.revoke_commit_state(commit_id, WithdrawCause::HostUndo);
        }
        if let Some(partial) = plan.partial {
            self.withdraw_derived(
                partial.commit_id,
                WithdrawCause::PartialDelete,
                WithdrawScope::Partial,
            );
        }
    }

    /// 本地有效左文与已上屏片段同步删掉尾部,避免下一轮把已删内容当成仍在文档里。
    fn trim_local_context(&mut self, units: u32) {
        if units == 0 {
            return;
        }
        truncate_utf16_tail(&mut self.context, units);
        truncate_utf16_tail(&mut self.committed_prefix, units);
    }

    pub(crate) fn note_neural_revocation(&mut self, commit_id: CommitId) {
        if self.revoked_commits.contains(&commit_id) {
            return;
        }
        if self.revoked_commits.len() >= MAX_REVOKED_NOTICES {
            self.revoked_commits.remove(0);
        }
        self.revoked_commits.push(commit_id);
    }
}

/// 从字符串末尾删掉 `units` 个 UTF-16 单元,保持字符边界。
fn truncate_utf16_tail(text: &mut String, units: u32) {
    let total: usize = text.encode_utf16().count();
    let keep = total.saturating_sub(units as usize);
    if keep == total {
        return;
    }
    let mut count = 0usize;
    let mut cut = text.len();
    for (at, ch) in text.char_indices() {
        if count >= keep {
            cut = at;
            break;
        }
        count += ch.len_utf16();
    }
    text.truncate(cut);
}
