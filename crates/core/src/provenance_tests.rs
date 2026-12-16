//! Phase 5A T06:精确撤回与连续性归属。
//!
//! 只覆盖撤回语义,不评估排序质量:
//!
//! * 退格完整删除刚提交的片段时,本次提交派生的词记忆、原串、纠正、
//!   skip/mispick 负反馈、近期选择、词序与英文词全部一起撤回;
//! * 部分删除只撤销整句/跨词词序,保留仍可证实的完整片段;
//! * 外部文本、断链、无锚点绝不生成长期负反馈;
//! * 撤回后重复/晚到 ACK 不得复活词库。

use std::sync::Arc;

use lueying_dict::Dictionary;
use lueying_memory::event::{CommitState, WithdrawCause, WriteProof};
use lueying_memory::provenance::WithdrawOutcome;

use crate::commit_intent::CommitExecutionMode;
use crate::user::set_sim_now;
use crate::{Config, Engine, Event, Key, PrivacyState};

const NOW: u64 = 1_800_000_000;
const WORDS: &str = "\
你\t100000\tni
尼\t40000\tni
妮\t30000\tni
好\t100000\thao
浩\t5000\thao
世界\t5000\tshi'jie
";

fn engine() -> Engine {
    let (dict, bad) = Dictionary::from_text(WORDS);
    assert_eq!(bad, 0);
    Engine::new(Arc::new(dict), Config::default())
}

fn deferred(engine: &mut Engine) {
    engine.set_commit_execution_mode(CommitExecutionMode::DeferredAck);
}

fn type_into(engine: &mut Engine, raw: &str) {
    for ch in raw.chars() {
        let key = if ch == '\'' {
            Key::Punct(ch)
        } else {
            Key::Letter(ch)
        };
        assert!(engine.process(key).is_empty());
    }
}

fn pick(engine: &mut Engine, text: &str) -> Vec<Event> {
    let index = engine
        .candidates_detailed()
        .iter()
        .position(|cand| cand.text == text && cand.action.is_none())
        .unwrap_or_else(|| panic!("没有候选 {text}: {:?}", engine.candidates()));
    engine.pick(index)
}

fn level(engine: &Engine, key: &str, word: &str) -> f64 {
    engine
        .user
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .level(key, word)
}

fn uses(engine: &Engine, key: &str, word: &str) -> u32 {
    engine
        .user
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .entries(key)
        .iter()
        .find(|entry| entry.word == word)
        .map_or(0, |entry| entry.memory.uses)
}

fn raw_level(engine: &Engine, typed: &str, word: &str) -> f64 {
    engine
        .user
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .raw_words(typed, "")
        .into_iter()
        .find(|(entry, _, _)| *entry == word)
        .map_or(0.0, |(_, level, _)| level)
}

fn backspace(engine: &mut Engine) {
    assert_eq!(
        engine.process(Key::Backspace),
        [Event::Passthrough(Key::Backspace)],
        "退格仍要照常直通宿主"
    );
}

#[test]
fn backspace_after_pick_withdraws_every_derived_contribution_once() {
    set_sim_now(NOW);
    let mut e = engine();
    {
        let mut user = e.user.write().unwrap_or_else(|p| p.into_inner());
        user.learn("ni", "你");
        user.learn("ni", "你");
    }
    let you_before = level(&e, "ni", "你");
    assert!(you_before > 0.0);

    type_into(&mut e, "ni");
    assert_eq!(pick(&mut e, "尼"), [Event::Commit("尼".into())]);
    let commit_id = e.last_applied_commit().expect("提交应已生效");
    assert_eq!(
        e.commit_state(commit_id),
        Some(CommitState::Applied),
        "退格前提交仍有效"
    );
    assert_eq!(uses(&e, "ni", "尼"), 1);
    assert!(
        level(&e, "ni", "你") < you_before,
        "越过「你」应记一次 skip 负反馈"
    );
    assert!(raw_level(&e, "ni", "尼") > 0.0);
    assert!(
        e.user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .recent_pick("full", "ni")
            .is_some(),
        "显式选词应留下近期选择"
    );

    backspace(&mut e);
    assert_eq!(e.commit_state(commit_id), Some(CommitState::Revoked));
    assert_eq!(uses(&e, "ni", "尼"), 0, "词记忆被精确撤销");
    assert_eq!(raw_level(&e, "ni", "尼"), 0.0, "原串记忆被精确撤销");
    assert!(
        level(&e, "ni", "你") >= you_before,
        "skip 负反馈恢复,不留下误伤"
    );
    assert!(
        e.user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .recent_pick("full", "ni")
            .is_none(),
        "近期选择被撤销"
    );
    assert_eq!(e.take_revoked_commits(), vec![commit_id]);

    let after = e.export_user();
    backspace(&mut e);
    assert_eq!(e.export_user(), after, "重复退格不二次扣分");
    assert!(e.take_revoked_commits().is_empty());

    let repeated = e
        .withdraw_commit(commit_id, WithdrawCause::HostUndo)
        .expect("已登记的提交");
    assert_eq!(repeated.state, CommitState::Revoked);
    assert_eq!(
        repeated.outcome,
        crate::TransitionOutcome::AlreadyRevoked,
        "重复撤回幂等"
    );
    assert_eq!(e.export_user(), after);
}

#[test]
fn one_backspace_after_an_english_word_only_shortens_it() {
    set_sim_now(NOW);
    let mut e = engine();
    type_into(&mut e, "github");
    assert_eq!(e.process(Key::Enter), [Event::Commit("github".into())]);
    assert_eq!(
        e.user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .english_entry("github")
            .map(|entry| entry.uses),
        Some(1)
    );
    // 只删掉一个字符不算整词撤回:证据仍可证实。
    backspace(&mut e);
    assert_eq!(
        e.user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .english_entry("github")
            .map(|entry| entry.uses),
        Some(1)
    );
    for _ in 0.."github".len() {
        backspace(&mut e);
    }
    assert!(
        e.user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .english_entry("github")
            .is_none(),
        "整词删完后英文词一起撤回"
    );
}

#[test]
fn partial_backspace_withdraws_sentence_and_transition_but_keeps_verified_prefix() {
    set_sim_now(NOW);
    let mut e = engine();
    type_into(&mut e, "nihaoshijie");
    assert_eq!(pick(&mut e, "你"), [Event::Commit("你".into())]);
    assert_eq!(pick(&mut e, "好"), [Event::Commit("好".into())]);
    assert_eq!(
        pick(&mut e, "世界"),
        [Event::Commit("世界".into())],
        "最后一段应是多字词,才能构造部分删除"
    );
    let commit_id = e.last_applied_commit().expect("提交应已生效");
    assert!(
        uses(&e, "ni'hao'shi'jie", "你好世界") > 0,
        "整句自动造词已生效"
    );
    assert!(uses(&e, "shi'jie", "世界") > 0, "完整片段本身也学过");

    // 删掉「界」:整句仍有「你」「好」「世」可证实,但整句/词序贡献必须撤回。
    backspace(&mut e);
    assert_eq!(
        uses(&e, "ni'hao'shi'jie", "你好世界"),
        0,
        "受影响整句贡献被撤销"
    );
    assert!(uses(&e, "shi'jie", "世界") > 0, "仍可证实的完整片段保留");
    assert!(
        e.take_revoked_commits().contains(&commit_id),
        "部分删除也要撤回神经缓存里的整条事件"
    );
    assert_eq!(
        e.commit_state(commit_id),
        Some(CommitState::Applied),
        "部分删除尚未让整条提交失效"
    );

    backspace(&mut e);
    assert_eq!(uses(&e, "shi'jie", "世界"), 0, "剩余片段删完后全部撤回");
}

#[test]
fn external_text_and_broken_chains_never_generate_negative_feedback() {
    set_sim_now(NOW);
    let mut e = engine();
    type_into(&mut e, "ni");
    assert_eq!(pick(&mut e, "你"), [Event::Commit("你".into())]);
    let commit_id = e.last_applied_commit().unwrap();
    let before = e.export_user();
    let before_level = level(&e, "ni", "你");

    // 宿主报回的外部正文不再以刚才的提交结尾:断链。
    e.update_host_context(Some("外部粘贴的正文"));
    backspace(&mut e);
    assert_eq!(e.commit_state(commit_id), Some(CommitState::Applied));
    assert_eq!(level(&e, "ni", "你"), before_level);
    assert_eq!(e.export_user(), before, "外部编辑不得改动词库");
    assert!(e.take_revoked_commits().is_empty());

    // 标点等没有学习意图的上屏也会切断连续链。
    let mut e = engine();
    type_into(&mut e, "ni");
    pick(&mut e, "你");
    let after_word = e.export_user();
    assert_eq!(e.process(Key::Punct('!')), [Event::Commit("！".into())]);
    backspace(&mut e);
    assert_eq!(e.export_user(), after_word, "标点后的退格不得误伤词库");

    // 隐私切换断链;已经生效的历史学习不被追溯抹掉,退格也不产生负反馈。
    let mut e = engine();
    type_into(&mut e, "ni");
    pick(&mut e, "你");
    let before = e.export_user();
    e.set_privacy_mode(PrivacyState::Private);
    backspace(&mut e);
    assert_eq!(e.export_user(), before);
    assert!(e.take_revoked_commits().is_empty());

    // 完全没有锚点时退格照常直通,不产生任何变化。
    let mut e = engine();
    backspace(&mut e);
    assert!(e.take_revoked_commits().is_empty());
}

#[test]
fn withdrawn_commit_never_revives_from_a_late_or_replayed_ack() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "ni");
    assert_eq!(pick(&mut e, "你"), [Event::Commit("你".into())]);
    let commit_id = e.pending_commit_intents()[0].commit_id;
    assert!(e.last_applied_commit().is_none(), "ACK 前不得学习");
    assert!(
        e.acknowledge_commit(commit_id, WriteProof::HostAck)
            .unwrap()
            .applies_learning()
    );
    assert_eq!(uses(&e, "ni", "你"), 1);

    backspace(&mut e);
    assert_eq!(uses(&e, "ni", "你"), 0);
    assert_eq!(e.commit_state(commit_id), Some(CommitState::Revoked));
    assert!(e.take_revoked_commits().contains(&commit_id));
    let after = e.export_user();

    for _ in 0..3 {
        let replay = e
            .acknowledge_commit(commit_id, WriteProof::HostAck)
            .expect("账本保留终态记录");
        assert!(!replay.applies_learning());
        assert_eq!(replay.state, CommitState::Revoked);
        assert_eq!(e.export_user(), after, "旧 ACK 不得复活词库");
    }
}

#[test]
fn backspace_before_ack_revokes_the_proposal_and_late_ack_is_discarded() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "ni");
    pick(&mut e, "你");
    let commit_id = e.pending_commit_intents()[0].commit_id;
    backspace(&mut e);
    assert!(e.pending_commit_intents().is_empty());
    assert_eq!(e.commit_state(commit_id), Some(CommitState::Revoked));

    let late = e
        .acknowledge_commit(commit_id, WriteProof::HostAck)
        .expect("账本保留终态记录");
    assert!(!late.applies_learning());
    assert_eq!(late.state, CommitState::Revoked);
    assert_eq!(uses(&e, "ni", "你"), 0, "晚到 ACK 不得晋升学习");
}

#[test]
fn withdrawing_mispick_restores_the_previous_evidence_without_inventing_uses() {
    set_sim_now(NOW);
    let mut e = engine();
    type_into(&mut e, "ni");
    pick(&mut e, "尼");
    backspace(&mut e);
    assert_eq!(uses(&e, "ni", "尼"), 0);

    // 同键改选「你」:对已经撤回的「尼」记一次误选,但不能凭空加回使用。
    type_into(&mut e, "ni");
    pick(&mut e, "你");
    backspace(&mut e);
    assert_eq!(uses(&e, "ni", "尼"), 0, "撤回误选只抵消负反馈,不能凭空加分");
    assert!(
        !e.user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .penalized("ni", "尼"),
        "撤回后误选记号也应还原"
    );
}

#[test]
fn withdrawing_a_reselection_cancels_the_mispick_penalty_without_double_counting() {
    set_sim_now(NOW);
    let mut e = engine();
    {
        let mut user = e.user.write().unwrap_or_else(|p| p.into_inner());
        user.learn("ni", "尼");
    }
    type_into(&mut e, "ni");
    pick(&mut e, "尼");
    assert_eq!(uses(&e, "ni", "尼"), 2);

    // 同键 60 秒内立刻改选:对「尼」记一次误选。
    type_into(&mut e, "ni");
    pick(&mut e, "你");
    assert!(
        e.user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .penalized("ni", "尼"),
        "改选应立即生效误选记号"
    );
    assert_eq!(uses(&e, "ni", "尼"), 1);

    // 撤回新提交:误选负反馈一起抵消,旧词回到改选前的证据。
    backspace(&mut e);
    assert_eq!(uses(&e, "ni", "尼"), 2, "只抵消一次减分,不重复扣");
    assert!(
        !e.user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .penalized("ni", "尼"),
        "撤回后误选记号还原"
    );
    assert_eq!(uses(&e, "ni", "你"), 0, "新选择的学习同样撤回");
}

#[test]
fn provenance_withdrawal_is_bounded_by_the_existing_sixty_second_window() {
    // 精确窗口与现有误选/待确认窗口同为 60 秒,不是新调参。
    assert_eq!(
        crate::commit_intent::PENDING_COMMIT_TTL_SECS,
        lueying_memory::provenance::PROVENANCE_RETENTION_SECS
    );
    let mut ledger = lueying_memory::provenance::ProvenanceLedger::new();
    let id = lueying_memory::event::IdentitySource::with_instance(1).next_commit();
    ledger.record(id, 0, 0, NOW, Vec::new());
    let report = ledger.withdraw(
        id,
        WithdrawCause::HostUndo,
        NOW + lueying_memory::provenance::PROVENANCE_RETENTION_SECS + 1,
        0,
        lueying_memory::provenance::WithdrawScope::Full,
    );
    assert_eq!(report.outcome, WithdrawOutcome::Unknown);
}
