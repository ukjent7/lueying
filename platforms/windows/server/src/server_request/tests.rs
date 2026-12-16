use super::*;
use lueying_render::panel::{GRID_COLS, GRID_MAX};

#[test]
fn grid_scrolling_restores_the_selected_slot_after_an_incomplete_last_row() {
    let mut state = crate::imp::visual_state();
    let len = 2 * GRID_MAX + 1;
    let texts: Vec<String> = (0..len)
        .map(|i| char::from_u32(0x4e00 + i as u32).unwrap().to_string())
        .collect();
    let entries: String = texts.iter().map(|text| format!("{text}\t1000\tni\n")).collect();
    let (dict, bad) = Dictionary::from_text(&entries);
    assert_eq!(bad, 0);
    // 这个用例只验证棋盘几何。默认注册表还会召回英文静态补全并追加在
    // 尾部,改变末行;换成构造的单字词典并清空模块,发布集合就只剩中文。
    {
        let state = Arc::get_mut(&mut state).unwrap();
        state.dict = Arc::new(dict);
        state.modules = Arc::new(lueying_core::module::Modules::new());
    }
    let session = 1;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "grid-scroll-test".into(),
    });
    for c in ['n', 'i'] {
        send(Request::Key {
            session,
            key: KeyMsg::Letter(c),
        });
    }
    let snapshot = || state.active_published().unwrap().view.clone();
    let published = snapshot().candidates;
    assert_eq!(published.len(), len);
    let mut actual = published.clone();
    let mut expected = texts.clone();
    actual.sort_unstable();
    expected.sort_unstable();
    assert_eq!(actual, expected, "发布集合必须与构造的 49 个单字完全一致");
    // 布局断言全部由已发布名单推导:4 列 6 行一屏。
    let grid = GridLayout::new(published.iter().map(String::as_str));
    let rows = len.div_ceil(GRID_COLS);
    assert_eq!(rows, 13, "49 个单字在 4 列棋盘里排 13 行");
    assert_eq!(grid.row_count(), rows);
    let last_offset = grid.page_offset(0, i32::MAX);
    assert_eq!(last_offset, 28, "末屏从第 7 行(序号 28)开始");
    assert_eq!(grid.window(last_offset), last_offset..len);
    assert_eq!(grid.window(last_offset).len(), 21, "末屏 28..49 共 21 项");
    // 13 行 × 每行最多 GRID_COLS 格 ⇒ 前 12 行整行,末行只落一项。
    assert_eq!(len - (rows - 1) * GRID_COLS, 1, "末行只有一项");
    send(Request::Expand { session });
    let slot = GRID_MAX - 1;
    send(Request::SelectIndex {
        session,
        index: slot,
    });

    for _ in 0..2 {
        send(Request::Page { session, delta: 1 });
        assert_eq!(snapshot().highlight - snapshot().grid_scroll, slot);
        send(Request::Page { session, delta: 1 });
        send(Request::Page { session, delta: 1 });
        assert_eq!(snapshot().grid_scroll, last_offset);
        assert_eq!(snapshot().highlight, len - 1);
        send(Request::Page { session, delta: -1 });
        assert_eq!(snapshot().highlight - snapshot().grid_scroll, slot);
        send(Request::Page { session, delta: -1 });
        assert_eq!(snapshot().highlight, slot);
    }

    send(Request::ScrollTo {
        session,
        offset: last_offset,
    });
    assert_eq!(snapshot().highlight, len - 1);
    send(Request::ScrollTo { session, offset: 0 });
    assert_eq!(snapshot().highlight, slot);

    send(Request::ScrollTo {
        session,
        offset: GRID_COLS,
    });
    let view = snapshot();
    assert_eq!(view.highlight - view.grid_scroll, slot);
    let reply = send(Request::Key {
        session,
        key: KeyMsg::Space,
    });
    assert_eq!(reply.commits, [view.candidates[view.highlight].clone()]);
}

/// 默认模块下的真实混输发布:49 个中文单字全部保留,英文静态补全只追加
/// 在尾部,且应答里的候选名单与发布视图逐项一致。
#[test]
fn default_modules_publish_every_chinese_single_and_only_the_english_tail() {
    let mut state = crate::imp::visual_state();
    let len = 2 * GRID_MAX + 1;
    let texts: Vec<String> = (0..len)
        .map(|i| char::from_u32(0x4e00 + i as u32).unwrap().to_string())
        .collect();
    let entries: String = texts.iter().map(|text| format!("{text}\t1000\tni\n")).collect();
    let (dict, bad) = Dictionary::from_text(&entries);
    assert_eq!(bad, 0);
    // 保留默认注册表(英文混输等),只换词典,走真实混输召回。
    Arc::get_mut(&mut state).unwrap().dict = Arc::new(dict);
    let session = 1;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "grid-mixed-test".into(),
    });
    let mut reply = Reply::default();
    for c in ['n', 'i'] {
        reply = send(Request::Key {
            session,
            key: KeyMsg::Letter(c),
        });
    }
    let published = state.active_published().unwrap().view.clone();
    assert_eq!(reply.candidates, published.candidates, "应答与发布视图一致");
    assert_eq!(reply.highlight, published.highlight);
    assert_eq!(reply.page_size, published.page_size);

    let candidates = &published.candidates;
    let first_extra = candidates
        .iter()
        .position(|text| !texts.contains(text))
        .unwrap_or(candidates.len());
    assert_eq!(first_extra, len, "49 个中文单字全部保留且排在英文之前");
    let extras = &candidates[len..];
    assert_eq!(
        extras.len(),
        lueying_ranking::publish::PublishPolicy::default().max_english_static,
        "静态英文补全走发布器的既有上限"
    );
    assert!(
        extras.iter().all(|text| {
            text.chars().all(|c| c.is_ascii_alphabetic())
                && text.to_ascii_lowercase().starts_with("ni")
        }),
        "追加来源必须是 `ni` 前缀的静态英文补全: {extras:?}"
    );
}

fn normal_context(session: u64, epoch: u64) -> Request {
    Request::Context {
        session,
        payload: lueying_protocol::ContextPayload {
            left: lueying_protocol::ContextText::Unknown,
            right: lueying_protocol::ContextText::Unknown,
            privacy: lueying_protocol::WirePrivacyState::Normal,
            hwnd: 0,
            epoch,
            sequence: epoch,
            anchor_revision: epoch,
            fallback_left: false,
            fallback_right: false,
            selection_non_empty: false,
        },
    }
}

fn private_context(session: u64, epoch: u64) -> Request {
    let Request::Context {
        session,
        mut payload,
    } = normal_context(session, epoch)
    else {
        unreachable!()
    };
    payload.privacy = lueying_protocol::WirePrivacyState::Private;
    Request::Context { session, payload }
}

/// 应用禁学是单调收紧:后续普通 Context 不能把它覆盖回可学习。
#[test]
fn app_disabled_learning_survives_normal_context_updates() {
    use lueying_memory::access::LearningMode;

    let state = crate::imp::visual_state();
    {
        let mut cfg = state
            .config
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        cfg.apps.insert(
            "blocked.exe".into(),
            lueying_server::config::AppOverride {
                punct: None,
                learning: Some(false),
            },
        );
    }
    let session = 1;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "blocked.exe".into(),
    });
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert_eq!(access.learning, LearningMode::Disabled);
    assert!(!access.can_capture);
    assert!(!access.can_persist);

    // 普通输入范围回报只改变隐私状态,不能放宽应用禁学。
    send(normal_context(session, 1));
    send(normal_context(session, 2));
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert_eq!(access.privacy, lueying_memory::access::PrivacyState::Normal);
    assert_eq!(access.learning, LearningMode::Disabled);
    assert!(!access.can_capture, "普通 Context 不得覆盖应用禁学");
    assert!(!access.can_persist);
}

/// 私密切换后全部权限关闭,代次递增;普通回报恢复后再次切私密继续递增。
#[test]
fn private_context_denies_everything_and_bumps_generation() {
    let state = crate::imp::visual_state();
    let session = 1;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "normal.exe".into(),
    });
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert!(access.can_capture);
    assert_eq!(access.privacy_generation, 0);

    send(private_context(session, 1));
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert!(access.is_restricted());
    assert!(!access.can_read_host);
    assert!(!access.can_capture);
    assert!(!access.can_expose);
    assert!(!access.can_persist);
    assert!(!access.can_use_neural_memory);
    assert!(!access.can_record_evaluation);
    assert_eq!(access.privacy_generation, 1);

    send(normal_context(session, 2));
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert!(access.can_capture);
    assert_eq!(access.privacy_generation, 1);

    send(private_context(session, 3));
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert!(access.is_restricted());
    assert!(!access.can_capture);
    assert_eq!(access.privacy_generation, 2);
}

/// 宿主真实 ACK 确认的提交必须进入长期记忆；整理后的不可变快照在默认
/// 配置下提升下一次候选收益。两个会话避免同会话同秒去重。
#[test]
fn confirmed_ack_feeds_long_term_memory_into_next_candidates() {
    let state = crate::imp::visual_state();
    let send = |request| dispatch(&state, request);

    for session in [1_u64, 2] {
        send(Request::Hello {
            session,
            host: "memory-flow.exe".into(),
        });
        for key in ['n', 'i'] {
            send(Request::Key {
                session,
                key: KeyMsg::Letter(key),
            });
        }
        let index = {
            let handle = state.session(session).expect("会话");
            let s = handle.lock();
            s.engine
                .candidates_detailed()
                .iter()
                .position(|candidate| candidate.text == "你")
                .expect("候选“你”")
        };
        let reply = send(Request::PickIndex { session, index });
        let meta = reply.commit_batch.expect("v5 提交批次");
        let outcomes = reply
            .commit_parts
            .iter()
            .filter(|part| part.commit_id.is_assigned())
            .map(|part| (part.commit_id, lueying_protocol::WireWriteProof::Applied))
            .collect::<Vec<_>>();
        assert!(!outcomes.is_empty(), "真实提交必须带写回身份");
        send(Request::CommitAck(lueying_protocol::CommitAckBatch {
            session: meta.session,
            incarnation: meta.incarnation,
            focus_epoch: meta.focus_epoch,
            batch_id: meta.batch_id,
            outcomes,
        }));
    }

    state.shared_memory.step_and_wait(64);
    for key in ['n', 'i'] {
        send(Request::Key {
            session: 1,
            key: KeyMsg::Letter(key),
        });
    }
    let gain = {
        let handle = state.session(1).expect("会话");
        let s = handle.lock();
        let pool = s.engine.candidate_pool();
        let candidate = pool
            .iter()
            .find(|candidate| candidate.text == "你")
            .expect("长期记忆候选");
        s.engine.long_term_rollout().gain(&candidate.personal)
    };
    assert!(gain > 0.0, "默认开启的长期记忆必须把已确认提交转成候选收益");
}
