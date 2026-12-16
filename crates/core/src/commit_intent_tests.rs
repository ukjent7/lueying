//! Phase 5A T03:提交意图、学习增量与延迟确认。
//!
//! 这些测试只覆盖事务边界,不评估排序质量:
//!
//! * `DeferredAck` 下所有提交路径在 ACK 前共享用户词库零变化;
//! * ACK 后学习才生效;
//! * 丢弃、取消、隐私切换、过期、重复 ACK、乱序 ACK 都不污染词库;
//! * `Immediate` 默认模式与旧行为一致。

use std::sync::Arc;

use lueying_dict::Dictionary;
use lueying_memory::event::{CommitState, DiscardReason, IntentProof, WriteProof};

use crate::commit_intent::{
    CommitExecutionMode, LearningAction, LearningDelta, PENDING_COMMIT_TTL_SECS, RecentPickRecord,
    apply_learning_delta,
};
use crate::module::{CandidateContext, Capability, Manifest, Module, Modules};
use crate::user::{MISPICK_SECS, RecentPick, UserDict, fragment_context, group_scope, set_sim_now};
use crate::{Candidate, Config, Engine, Event, Key, PrivacyState};

const NOW: u64 = 1_800_000_000;
const WORDS: &str = "\
你\t100000\tni
尼\t40000\tni
妮\t30000\tni
泥\t20000\tni
拟\t10000\tni
好\t100000\thao
浩\t5000\thao
";

fn engine() -> Engine {
    let (dict, bad) = Dictionary::from_text(WORDS);
    assert_eq!(bad, 0);
    Engine::new(Arc::new(dict), Config::default())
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
    assert_eq!(engine.comp.as_ref().unwrap().raw, raw);
}

fn position(engine: &Engine, text: &str) -> usize {
    engine
        .cands
        .iter()
        .position(|cand| cand.text == text)
        .unwrap()
}

/// 共享用户词库的完整可观察状态:修订号与导出内容。
fn snapshot(engine: &Engine) -> (u64, String) {
    let user = engine.user.read().unwrap_or_else(|p| p.into_inner());
    (user.revision(), user.export())
}

fn deferred(engine: &mut Engine) {
    engine.set_commit_execution_mode(CommitExecutionMode::DeferredAck);
}

#[test]
fn deferred_enter_commit_keeps_user_unchanged_until_ack() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "hello");
    let before = snapshot(&e);

    assert_eq!(e.process(Key::Enter), [Event::Commit("hello".into())]);
    assert_eq!(snapshot(&e), before, "回车确认在 ACK 前不得写词库");

    let intents = e.pending_commit_intents();
    assert_eq!(intents.len(), 1);
    let intent = &intents[0];
    assert_eq!(intent.intent_proof, IntentProof::EnterConfirm);
    assert_eq!(intent.canonical_text, "hello");
    assert_eq!(intent.committed_text, "hello");
    assert!(intent.composition_id.is_assigned());
    assert_eq!(intent.ordinal, 1);
    assert!(
        intent
            .learning_delta
            .actions()
            .iter()
            .any(|action| matches!(
                action,
                LearningAction::LearnEnglish { word } if word == "hello"
            ))
    );
    let id = intent.commit_id;

    let applied = e
        .acknowledge_commit(id, WriteProof::HostAck)
        .expect("待确认提交");
    assert!(applied.applies_learning());
    assert_ne!(snapshot(&e), before, "ACK 后学习才生效");
    assert_eq!(
        e.user.read().unwrap().english_entry("hello").unwrap().uses,
        1
    );
    assert!(e.pending_commit_intents().is_empty());

    let before_replay = snapshot(&e);
    let replay = e.acknowledge_commit(id, WriteProof::HostAck).unwrap();
    assert!(!replay.applies_learning());
    assert_eq!(replay.state, CommitState::Applied);
    assert_eq!(snapshot(&e), before_replay, "重复 ACK 不得重复学习");
}

#[test]
fn deferred_explicit_pick_applies_only_after_ack() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "ni");
    let before = snapshot(&e);
    let index = position(&e, "你");

    assert_eq!(e.pick(index), [Event::Commit("你".into())]);
    assert_eq!(snapshot(&e), before, "显式选词在 ACK 前不得写词库");
    let intents = e.pending_commit_intents();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].intent_proof, IntentProof::ExplicitSelection);
    assert_eq!(intents[0].candidate_id.0, index as u32);
    assert_eq!(intents[0].consumed_range, (0, 2));
    assert_eq!(intents[0].raw_span, (0, 2));
    assert!(
        intents[0]
            .learning_delta
            .actions()
            .iter()
            .any(|action| matches!(
                action,
                LearningAction::Learn { key, word } if key == "ni" && word == "你"
            ))
    );
    let id = intents[0].commit_id;

    assert!(
        e.acknowledge_commit(id, WriteProof::HostAck)
            .unwrap()
            .applies_learning()
    );
    let user = e.user.read().unwrap();
    assert!(
        user.entries("ni").iter().any(|entry| entry.word == "你"),
        "确认后词条才写入"
    );
    assert!(
        user.recent_pick("full", "ni").is_some(),
        "确认后近期选择生效"
    );
    drop(user);
    assert!(e.pending_commit_intents().is_empty());
}

#[test]
fn deferred_auto_commit_from_punctuation_keeps_user_unchanged() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "ni");
    let before = snapshot(&e);

    let events = e.process(Key::Punct(','));
    assert_eq!(events[0], Event::Commit("你".into()));
    assert_eq!(snapshot(&e), before, "自动落定在 ACK 前不得写词库");

    let intents = e.pending_commit_intents();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].intent_proof, IntentProof::AutoCommit);
    let id = intents[0].commit_id;

    assert!(
        e.acknowledge_commit(id, WriteProof::HostAck)
            .unwrap()
            .applies_learning()
    );
    assert!(
        e.user
            .read()
            .unwrap()
            .entries("ni")
            .iter()
            .any(|entry| entry.word == "你")
    );
}

#[test]
fn deferred_segmented_phrase_learns_only_after_each_ack() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "ni'hao");
    let before = snapshot(&e);

    let first = position(&e, "你");
    assert_eq!(e.pick(first), [Event::Commit("你".into())]);
    assert_eq!(snapshot(&e), before);
    assert_eq!(e.pending_commit_intents().len(), 1);

    let second = position(&e, "好");
    assert_eq!(e.pick(second), [Event::Commit("好".into())]);
    assert_eq!(snapshot(&e), before, "分段落定在 ACK 前不得写词库");

    let intents = e.pending_commit_intents();
    assert_eq!(intents.len(), 2);
    assert_eq!(intents[0].composition_id, intents[1].composition_id);
    assert_eq!((intents[0].ordinal, intents[1].ordinal), (1, 2));
    assert!(
        intents[1]
            .learning_delta
            .actions()
            .iter()
            .any(|action| matches!(
                action,
                LearningAction::Learn { key, word } if key == "ni'hao" && word == "你好"
            ))
    );
    assert!(
        intents[1]
            .learning_delta
            .actions()
            .iter()
            .any(|action| matches!(
                action,
                LearningAction::LearnRaw { typed, word, .. } if typed == "nihao" && word == "你好"
            ))
    );
    let ids: Vec<_> = intents.iter().map(|intent| intent.commit_id).collect();

    for id in ids {
        assert!(
            e.acknowledge_commit(id, WriteProof::HostAck)
                .unwrap()
                .applies_learning()
        );
    }
    let user = e.user.read().unwrap();
    assert!(
        user.entries("ni'hao")
            .iter()
            .any(|entry| entry.word == "你好"),
        "整句自动造词在 ACK 后生效"
    );
    assert!(
        !user.raw_words("nihao", "").is_empty(),
        "原样击键记忆在 ACK 后生效"
    );
}

#[test]
fn deferred_english_confirmation_waits_for_ack() {
    struct EnglishCompletion;
    impl Module for EnglishCompletion {
        fn manifest(&self) -> Manifest {
            Manifest {
                id: "test-english",
                name: "Test English completion",
                version: "1",
                capabilities: &[Capability::Candidates],
                triggers: &[],
            }
        }

        fn candidates(&self, ctx: &CandidateContext<'_>, cands: &mut Vec<Candidate>) {
            if ctx.raw == "gith" {
                let mut cand = Candidate::whole(ctx.raw.len(), "GitHub", 0.0);
                cand.verbatim_english = true;
                cand.full = false;
                cands.insert(0, cand);
            }
        }
    }

    set_sim_now(NOW);
    let mut e = engine().with_modules(Arc::new(
        Modules::new().register(Arc::new(EnglishCompletion)),
    ));
    deferred(&mut e);
    type_into(&mut e, "gith");
    let before = snapshot(&e);
    let index = position(&e, "GitHub");

    assert_eq!(e.pick(index), [Event::Commit("GitHub".into())]);
    assert_eq!(snapshot(&e), before, "英文确认在 ACK 前不得写词库");
    let intents = e.pending_commit_intents();
    assert_eq!(intents.len(), 1);
    assert_eq!(intents[0].intent_proof, IntentProof::EnglishConfirm);
    assert!(
        intents[0]
            .learning_delta
            .actions()
            .iter()
            .any(|action| matches!(
                action,
                LearningAction::LearnEnglish { word } if word == "GitHub"
            ))
    );
    let id = intents[0].commit_id;

    assert!(
        e.acknowledge_commit(id, WriteProof::HostAck)
            .unwrap()
            .applies_learning()
    );
    assert_eq!(
        e.user.read().unwrap().english_entry("github").unwrap().uses,
        1
    );
}

#[test]
fn deferred_negative_feedback_is_pending_until_ack() {
    set_sim_now(NOW);
    let mut e = engine();
    {
        let mut user = e.user.write().unwrap();
        user.learn("ni", "你");
        user.learn("ni", "你");
    }
    deferred(&mut e);
    type_into(&mut e, "ni");
    let before = snapshot(&e);
    let level_before = e.user.read().unwrap().level("ni", "你");
    let index = position(&e, "尼");

    assert_eq!(e.pick(index), [Event::Commit("尼".into())]);
    assert_eq!(snapshot(&e), before, "跳过负反馈在 ACK 前不得写词库");
    let intents = e.pending_commit_intents();
    assert!(
        intents[0]
            .learning_delta
            .actions()
            .iter()
            .any(|action| matches!(
                action,
                LearningAction::Skip { key, word } if key == "ni" && word == "你"
            ))
    );
    let id = intents[0].commit_id;

    assert!(
        e.acknowledge_commit(id, WriteProof::HostAck)
            .unwrap()
            .applies_learning()
    );
    let user = e.user.read().unwrap();
    assert!(
        user.level("ni", "你") < level_before,
        "ACK 后跳过的候选才被减弱"
    );
    assert!(user.level("ni", "尼") > 0.0);
    drop(user);

    // 同一串击键下立刻改选:误选也是负反馈,同样等 ACK。
    type_into(&mut e, "ni");
    let before_second = snapshot(&e);
    let index = position(&e, "你");
    assert_eq!(e.pick(index), [Event::Commit("你".into())]);
    assert_eq!(snapshot(&e), before_second, "误选在 ACK 前不得写词库");
    let intents = e.pending_commit_intents();
    assert!(
        intents[0]
            .learning_delta
            .actions()
            .iter()
            .any(|action| matches!(
                action,
                LearningAction::Mispick { key, word } if key == "ni" && word == "尼"
            ))
    );
    let id = intents[0].commit_id;
    assert!(
        e.acknowledge_commit(id, WriteProof::HostAck)
            .unwrap()
            .applies_learning()
    );
    assert!(
        e.user.read().unwrap().penalized("ni", "尼"),
        "ACK 后误选记号才生效"
    );
}

#[test]
fn discard_and_cancel_never_touch_the_shared_user() {
    set_sim_now(NOW);
    for reason in [DiscardReason::Failed, DiscardReason::Cancelled] {
        let mut e = engine();
        deferred(&mut e);
        type_into(&mut e, "ni");
        let before = snapshot(&e);
        let index = position(&e, "你");
        e.pick(index);
        let id = e.pending_commit_intents()[0].commit_id;

        let discarded = e.discard_commit(id, reason).unwrap();
        assert!(discarded.is_discarded());
        assert_eq!(discarded.state, CommitState::Discarded);
        assert_eq!(snapshot(&e), before, "{reason:?} 不得写词库");
        assert!(e.pending_commit_intents().is_empty());

        let repeated = e.discard_commit(id, reason).unwrap();
        assert!(!repeated.applies_learning());
        assert_eq!(repeated.state, CommitState::Discarded);
        let ack = e.acknowledge_commit(id, WriteProof::HostAck).unwrap();
        assert!(!ack.applies_learning());
        assert_eq!(ack.state, CommitState::Discarded);
        assert_eq!(snapshot(&e), before, "丢弃后迟到的 ACK 不得写词库");
    }
}

#[test]
fn privacy_switch_discards_pending_commits_without_learning() {
    set_sim_now(NOW);
    for mode in [PrivacyState::Private, PrivacyState::Unknown] {
        let mut e = engine();
        deferred(&mut e);
        type_into(&mut e, "ni");
        let before = snapshot(&e);
        let index = position(&e, "你");
        e.pick(index);
        let id = e.pending_commit_intents()[0].commit_id;

        e.set_privacy_mode(mode);
        assert_eq!(snapshot(&e), before, "{mode:?} 切换不得写词库");
        assert!(
            e.pending_commit_intents().is_empty(),
            "隐私切换后无待确认提交"
        );

        let ack = e.acknowledge_commit(id, WriteProof::HostAck).unwrap();
        assert!(!ack.applies_learning());
        assert_eq!(ack.state, CommitState::Discarded);
        assert_eq!(
            ack.outcome,
            crate::TransitionOutcome::AlreadyDiscarded,
            "代次失效后旧 ACK 只会得到已丢弃"
        );
        assert_eq!(snapshot(&e), before);

        // 回到普通范围也不得让旧代次的提交复活。
        e.set_privacy_mode(PrivacyState::Normal);
        let ack = e.acknowledge_commit(id, WriteProof::HostAck).unwrap();
        assert!(!ack.applies_learning());
        assert_eq!(snapshot(&e), before);
    }
}

#[test]
fn expired_commit_is_discarded_without_learning() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "ni");
    let before = snapshot(&e);
    let index = position(&e, "你");
    e.pick(index);
    let id = e.pending_commit_intents()[0].commit_id;

    set_sim_now(NOW + PENDING_COMMIT_TTL_SECS + 1);
    let expired = e.expire_pending_commits();
    assert_eq!(expired.len(), 1);
    assert_eq!(expired[0].state, CommitState::Discarded);
    assert!(expired[0].is_discarded());
    assert_eq!(snapshot(&e), before, "过期不得写词库");
    assert!(e.pending_commit_intents().is_empty());
    assert!(e.expire_pending_commits().is_empty(), "重复过期清理幂等");

    let ack = e.acknowledge_commit(id, WriteProof::HostAck).unwrap();
    assert!(!ack.applies_learning());
    assert_eq!(ack.state, CommitState::Discarded);
    assert_eq!(snapshot(&e), before);
}

#[test]
fn late_ack_without_an_expiry_sweep_is_still_discarded() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "ni");
    let before = snapshot(&e);
    let index = position(&e, "你");
    e.pick(index);
    let id = e.pending_commit_intents()[0].commit_id;

    set_sim_now(NOW + PENDING_COMMIT_TTL_SECS + 1);
    let ack = e.acknowledge_commit(id, WriteProof::HostAck).unwrap();
    assert!(!ack.applies_learning());
    assert_eq!(ack.state, CommitState::Discarded);
    assert_eq!(snapshot(&e), before, "没有显式清理也不得让过期提交生效");
}

#[test]
fn out_of_order_ack_each_commit_exactly_once() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "ni");
    e.pick(position(&e, "你"));
    let first = e.pending_commit_intents()[0].commit_id;
    type_into(&mut e, "hao");
    e.pick(position(&e, "好"));
    let second = e.pending_commit_intents()[1].commit_id;

    // 后提交先确认,再确认先提交。
    assert!(
        e.acknowledge_commit(second, WriteProof::HostAck)
            .unwrap()
            .applies_learning()
    );
    assert!(
        e.acknowledge_commit(first, WriteProof::HostAck)
            .unwrap()
            .applies_learning()
    );
    assert!(e.pending_commit_intents().is_empty());
    let after = snapshot(&e);
    let user = e.user.read().unwrap();
    assert!(user.entries("ni").iter().any(|entry| entry.word == "你"));
    assert!(user.entries("hao").iter().any(|entry| entry.word == "好"));
    drop(user);

    let replay = e.acknowledge_commit(first, WriteProof::HostAck).unwrap();
    assert!(!replay.applies_learning());
    assert_eq!(replay.outcome, crate::TransitionOutcome::AlreadyApplied);
    assert_eq!(snapshot(&e), after, "乱序重放不得重复学习");
}

#[test]
fn withdraw_keeps_shared_user_unchanged_and_blocks_later_ack() {
    set_sim_now(NOW);
    let mut e = engine();
    deferred(&mut e);
    type_into(&mut e, "ni");
    let before = snapshot(&e);
    e.pick(position(&e, "你"));
    let id = e.pending_commit_intents()[0].commit_id;

    let withdrawn = e
        .withdraw_commit(id, crate::WithdrawCause::Mispick)
        .unwrap();
    assert_eq!(withdrawn.state, CommitState::Revoked);
    assert_eq!(snapshot(&e), before);
    assert!(e.pending_commit_intents().is_empty());

    let repeated = e
        .withdraw_commit(id, crate::WithdrawCause::Mispick)
        .unwrap();
    assert_eq!(repeated.outcome, crate::TransitionOutcome::AlreadyRevoked);
    let ack = e.acknowledge_commit(id, WriteProof::HostAck).unwrap();
    assert!(!ack.applies_learning());
    assert_eq!(ack.state, CommitState::Revoked);
    assert_eq!(snapshot(&e), before);
}

#[test]
fn immediate_mode_applies_learning_once_with_no_pending_intent() {
    set_sim_now(NOW);
    let mut e = engine();
    assert_eq!(e.commit_execution_mode(), CommitExecutionMode::Immediate);
    type_into(&mut e, "ni");
    let before = snapshot(&e);
    e.pick(position(&e, "你"));
    assert_ne!(snapshot(&e), before, "默认兼容模式必须保持旧行为");
    assert!(
        e.pending_commit_intents().is_empty(),
        "立即模式不留下待确认提交"
    );
    let applied_at = snapshot(&e);
    // 立即模式的提交已在内部确认;再跑一次过期清理也不会回退任何状态。
    set_sim_now(NOW + PENDING_COMMIT_TTL_SECS + 1);
    assert!(e.expire_pending_commits().is_empty());
    assert_eq!(snapshot(&e), applied_at);
}

#[test]
fn learning_delta_replay_matches_direct_user_learning() {
    set_sim_now(NOW);
    let mut direct = UserDict::new();
    direct.learn("ni", "你");
    direct.learn_fragment_scoped("ni'hao", "你好", fragment_context("今天"));
    direct.learn_english("GitHub");
    direct.skip("ni", "尼");
    direct.mispick("ni", "你");
    direct.correction("ni", "你");
    direct.learn_groups_scoped(1, group_scope("今天"));
    direct.learn_transitions(Some("你"), &["好".to_string()]);
    direct.learn_raw_scoped("nihao", "你好", fragment_context("今天"));
    let pick = RecentPick {
        word: "你".into(),
        display: "你".into(),
        key: "ni".into(),
        spans: vec![(0, 2)],
        exact: true,
        trusted: true,
        at: NOW,
    };
    direct.remember_pick("full", "ni", pick);

    let mut delta = LearningDelta::new();
    delta.push(LearningAction::Learn {
        key: "ni".into(),
        word: "你".into(),
    });
    delta.push(LearningAction::LearnFragment {
        key: "ni'hao".into(),
        word: "你好".into(),
        scope: fragment_context("今天"),
    });
    delta.push(LearningAction::LearnEnglish {
        word: "GitHub".into(),
    });
    delta.push(LearningAction::Skip {
        key: "ni".into(),
        word: "尼".into(),
    });
    delta.push(LearningAction::Mispick {
        key: "ni".into(),
        word: "你".into(),
    });
    delta.push(LearningAction::Correction {
        key: "ni".into(),
        word: "你".into(),
    });
    delta.push(LearningAction::LearnGroups {
        mask: 1,
        scope: group_scope("今天"),
    });
    delta.push(LearningAction::LearnTransitions {
        previous: Some("你".into()),
        words: vec!["好".into()],
    });
    delta.push(LearningAction::LearnRaw {
        typed: "nihao".into(),
        word: "你好".into(),
        scope: fragment_context("今天"),
    });
    delta.push(LearningAction::RememberPick {
        scheme: "full",
        pick: RecentPickRecord {
            typed: "ni".into(),
            word: "你".into(),
            display: "你".into(),
            key: "ni".into(),
            spans: vec![(0, 2)],
            exact: true,
            trusted: true,
            at: NOW,
        },
    });

    let mut replay = UserDict::new();
    apply_learning_delta(&mut replay, &delta);
    assert_eq!(replay.revision(), direct.revision(), "动作次数必须一一对应");
    assert_eq!(replay.export(), direct.export(), "增量回放必须逐比特一致");
    assert_eq!(
        replay
            .recent_pick("full", "ni")
            .map(|pick| pick.word.as_str()),
        direct
            .recent_pick("full", "ni")
            .map(|pick| pick.word.as_str())
    );
}

#[test]
fn mispick_window_uses_the_existing_sixty_second_constant() {
    // 事务确认窗口沿用规格 2.7 的 60 秒,不是新调参。
    assert_eq!(PENDING_COMMIT_TTL_SECS, MISPICK_SECS);
}
