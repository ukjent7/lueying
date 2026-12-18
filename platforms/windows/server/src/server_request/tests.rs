use super::*;
use lueying_render::panel::{GRID_COLS, GRID_MAX};

#[test]
fn grid_scrolling_restores_the_selected_slot_after_an_incomplete_last_row() {
    let mut state = crate::imp::visual_state();
    let len = 2 * GRID_MAX + 1;
    let texts: Vec<String> = (0..len)
        .map(|i| char::from_u32(0x4e00 + i as u32).unwrap().to_string())
        .collect();
    let entries: String = texts
        .iter()
        .map(|text| format!("{text}\t1000\tni\n"))
        .collect();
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
    let entries: String = texts
        .iter()
        .map(|text| format!("{text}\t1000\tni\n"))
        .collect();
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
    // 初始隐私态是未知:未收到明确非私密上下文前没有任何个人证据权限。
    // 初始 Unknown 本身已经把代次从默认 Normal 推进一格。
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert!(access.is_restricted());
    assert!(!access.can_capture);
    assert_eq!(access.privacy_generation, 1);

    send(normal_context(session, 1));
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert!(access.can_capture);
    assert_eq!(access.privacy_generation, 1);

    send(private_context(session, 2));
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
    assert_eq!(access.privacy_generation, 2);

    send(normal_context(session, 3));
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert!(access.can_capture);
    assert_eq!(access.privacy_generation, 2);

    send(private_context(session, 4));
    let access = state
        .session(session)
        .unwrap()
        .lock()
        .engine
        .memory_access();
    assert!(access.is_restricted());
    assert!(!access.can_capture);
    assert_eq!(access.privacy_generation, 3);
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
        // 未知初态不学习;先收到明确非私密且已授权的上下文才开放个人通道。
        send(normal_context(session, 1));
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

/// 个人证据相关测试会改 LOCALAPPDATA;串行执行,避免并行测试互相污染。
static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn set_local_appdata(path: &std::path::Path) -> Option<std::ffi::OsString> {
    let previous = std::env::var_os("LOCALAPPDATA");
    // 2024 edition 起环境变量修改是 unsafe;测试进程内串行使用。
    unsafe { std::env::set_var("LOCALAPPDATA", path) };
    previous
}

fn restore_local_appdata(previous: Option<std::ffi::OsString>) {
    unsafe {
        match previous {
            Some(value) => std::env::set_var("LOCALAPPDATA", value),
            None => std::env::remove_var("LOCALAPPDATA"),
        }
    }
}

fn session_access(state: &crate::imp::State, session: u64) -> lueying_memory::access::MemoryAccess {
    state
        .session(session)
        .expect("会话存在")
        .lock()
        .engine
        .memory_access()
}

/// 未知初态默认无个人证据:按键仍可安全打字,收到明确 Normal 上下文前
/// 不读宿主正文、不学、不暴露个人记忆。
#[test]
fn initial_unknown_privacy_denies_personal_evidence_until_explicit_normal_context() {
    let state = crate::imp::visual_state();
    let session = 21;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "unknown-initial.exe".into(),
    });

    let access = session_access(&state, session);
    assert!(access.is_restricted(), "初始必须是未知/受限");
    assert!(!access.can_read_host);
    assert!(!access.can_capture);
    assert!(!access.can_expose);
    assert!(!access.can_persist);

    // 基础打字不受影响:拼音照常组合。
    let reply = send(Request::Key {
        session,
        key: KeyMsg::Letter('n'),
    });
    assert!(!reply.passthrough);
    assert_eq!(reply.preedit, "n");

    // 没有明确 Normal 上下文时,合法按键也不会把这一个键学进共享词库。
    let before = state.user.read().unwrap().len();
    send(Request::Key {
        session,
        key: KeyMsg::Letter('i'),
    });
    assert_eq!(
        state.user.read().unwrap().len(),
        before,
        "未知初态不得写入学习证据"
    );

    send(normal_context(session, 1));
    let access = session_access(&state, session);
    assert!(!access.is_restricted());
    assert!(access.can_read_host);
    assert!(access.can_capture);
    assert!(access.can_expose);
    assert!(access.can_persist);
}

/// 受限宿主(低完整性/AppContainer/受限令牌)只拿到基础输入能力:
/// 打字成功,但个人读写、学习与管理一次都不能发生。
#[test]
fn restricted_host_types_but_never_reads_or_writes_personal_evidence() {
    let state = crate::imp::visual_state();
    let session = 22;
    let grant = SessionGrant::basic_only(22, lueying_protocol::PROTOCOL_VERSION);
    assert!(!grant.can_read_personal());
    assert!(!grant.can_write_personal());
    let send = |request| dispatch_with_grant(&state, request, Some(grant));
    send(Request::Hello {
        session,
        host: "restricted-host.exe".into(),
    });

    let mut reply = Reply::default();
    for key in ['n', 'i'] {
        reply = send(Request::Key {
            session,
            key: KeyMsg::Letter(key),
        });
    }
    assert_eq!(reply.preedit, "ni", "受限宿主必须能安全打字");
    assert!(!reply.passthrough);

    // 即使收到 Normal 上下文,没有个人能力位也不能开放个人证据。
    send(normal_context(session, 1));
    let access = session_access(&state, session);
    assert!(!access.can_read_host);
    assert!(!access.can_capture);
    assert!(!access.can_expose);
    assert!(!access.can_persist);
    let handle = state.session(session).expect("会话");
    let s = handle.lock();
    assert_eq!(s.grant, grant);
    assert_eq!(
        s.ticket.capability_mask,
        lueying_protocol::CapabilitySet::BASIC_INPUT,
        "票据只能带基础输入位"
    );
    drop(s);

    // 写回证明是学习入口:没有 PersonalWrite,ACK 必须被整条拒绝。
    let ack = Request::CommitAck(lueying_protocol::CommitAckBatch {
        session,
        ..lueying_protocol::CommitAckBatch::default()
    });
    let reply = send(ack);
    assert!(reply.commits.is_empty());
    assert!(reply.preedit.is_empty());
    assert_eq!(
        state.user.read().unwrap().len(),
        0,
        "受限宿主不能通过 ACK 写入学习"
    );
}

/// 回落通道服务的是系统 shell/输入宿主(AppContainer/低完整性),不能因为
/// 它在服务进程内直接 dispatch 就继承全权限;只能安全基础打字。
#[test]
fn fallback_session_is_basic_only_even_inside_the_server_process() {
    let state = crate::imp::visual_state();
    let session = crate::imp::fallback::SESSION;
    dispatch(
        &state,
        Request::Hello {
            session,
            host: "TextInputHost.exe".into(),
        },
    );
    let access = session_access(&state, session);
    assert!(!access.can_read_host);
    assert!(!access.can_capture);
    assert!(!access.can_expose);
    assert!(!access.can_persist);
    let handle = state.session(session).expect("回落会话");
    let s = handle.lock();
    assert_eq!(
        s.ticket.capability_mask,
        lueying_protocol::CapabilitySet::BASIC_INPUT
    );
    drop(s);
}

/// 旧协议(v3/v4)即使对端身份完整也只协商到基础输入:不授予学习/管理。
#[test]
fn legacy_protocol_sessions_never_learn_or_manage_even_with_normal_context() {
    let state = crate::imp::visual_state();
    let session = 23;
    let grant = SessionGrant::basic_only(23, lueying_protocol::V4_PROTOCOL_VERSION);
    let send = |request| dispatch_with_grant(&state, request, Some(grant));
    send(Request::Hello {
        session,
        host: "legacy-v4.exe".into(),
    });
    send(normal_context(session, 1));

    let access = session_access(&state, session);
    // 隐私态可以是 Normal,但没有个人能力位时读/写/暴露仍全部关闭;
    // 对外按受限处理(不读宿主正文)。
    assert!(!access.can_read_host);
    assert!(!access.can_capture);
    assert!(!access.can_persist);
    let handle = state.session(session).expect("会话");
    let s = handle.lock();
    assert!(s.private);
    assert_eq!(s.wire_version, lueying_protocol::V4_PROTOCOL_VERSION);
    assert_eq!(
        s.ticket.capability_mask,
        lueying_protocol::CapabilitySet::BASIC_INPUT
    );
    drop(s);

    // 旧协议连接上的导出请求也拿不到管理能力(管道层同样会拒)。
    let reply = send(Request::ExportUser);
    assert!(reply.user.is_empty());
    assert_eq!(reply.user_entries, 0);
}

/// 跨连接与旧实例代次:请求必须在改状态前被拒,旧连接不能继续写学习。
#[test]
fn cross_connection_and_stale_generation_requests_are_rejected_before_state_changes() {
    use lueying_protocol::CapabilitySet;

    let state = crate::imp::visual_state();
    let session = 24;
    let full = CapabilitySet::BASIC_INPUT
        .union(CapabilitySet::PERSONAL_READ)
        .union(CapabilitySet::PERSONAL_WRITE)
        .union(CapabilitySet::MANAGE);
    let owner = SessionGrant::new(7, lueying_protocol::V6_PROTOCOL_VERSION, full);
    let intruder = SessionGrant::new(8, lueying_protocol::V6_PROTOCOL_VERSION, full);
    dispatch_with_grant(
        &state,
        Request::Hello {
            session,
            host: "cross-conn.exe".into(),
        },
        Some(owner),
    );
    dispatch_with_grant(&state, normal_context(session, 1), Some(owner));
    let before = {
        let handle = state.session(session).expect("会话");
        let s = handle.lock();
        (s.view.preedit.clone(), s.engine.revision(), s.ticket)
    };

    // 另一条连接拿着同一会话号:拒绝,且不推进票据/不按键。
    let reply = dispatch_with_grant(
        &state,
        Request::Key {
            session,
            key: KeyMsg::Letter('n'),
        },
        Some(intruder),
    );
    assert!(reply.passthrough, "被拒按键必须直通,不能吞键");
    let after = {
        let handle = state.session(session).expect("会话");
        let s = handle.lock();
        (s.view.preedit.clone(), s.engine.revision(), s.ticket)
    };
    assert_eq!(before, after, "跨连接请求不得改会话状态");

    // 旧实例代次的票据:重连后旧代立即失效。
    {
        let handle = state.session(session).expect("会话");
        let mut s = handle.lock();
        s.ticket.instance_gen = s.incarnation.wrapping_add(97);
    }
    let reply = dispatch_with_grant(
        &state,
        Request::Key {
            session,
            key: KeyMsg::Letter('i'),
        },
        Some(owner),
    );
    assert!(reply.passthrough, "旧代票据不能继续写入");
    let after = {
        let handle = state.session(session).expect("会话");
        let s = handle.lock();
        (s.view.preedit.clone(), s.engine.revision())
    };
    assert_eq!((before.0.clone(), before.1), after, "旧代请求不得推进会话");
}

/// Shutdown 不是隐式明文导出边界:共享混合词库里的自动学习证据绝不落盘。
#[test]
fn shutdown_never_writes_the_shared_mixed_user_dictionary_to_user_tsv() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let directory = tempfile::tempdir().expect("临时目录");
    let previous = set_local_appdata(directory.path());
    let state = crate::imp::visual_state();
    // 模拟自动学习:内存里有内容,但任何显式用户动作都没有发生。
    state
        .user
        .write()
        .unwrap_or_else(|p| p.into_inner())
        .learn("zidong", "自动");
    let reply = dispatch(&state, Request::Shutdown);
    restore_local_appdata(previous);

    assert!(reply.commits.is_empty());
    assert!(
        !directory.path().join("lueying").join("user.tsv").exists(),
        "Shutdown 绝不能把共享混合词库 flush 到 user.tsv"
    );
}

/// 导入只改显式来源并只落显式快照;导出也只看显式来源,自动学习不出门。
#[test]
fn import_persists_only_explicit_entries_and_export_excludes_automatic_learning() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let directory = tempfile::tempdir().expect("临时目录");
    let previous = set_local_appdata(directory.path());
    let state = crate::imp::visual_state();
    state
        .manual_overwrite_allowed
        .store(true, Ordering::Release);
    state
        .user
        .write()
        .unwrap_or_else(|p| p.into_inner())
        .learn("zidong", "自动");

    let reply = dispatch(
        &state,
        Request::ImportUser {
            text: "w\tnihao\t你好\t3\t1\t0\t0\n".into(),
        },
    );
    assert_eq!(reply.user_entries, 1, "显式快照只有用户导入的一条");
    let path = directory.path().join("lueying").join("user.tsv");
    let saved = std::fs::read_to_string(&path).expect("导入必须原子写显式快照");
    assert!(saved.contains("你好"));
    assert!(!saved.contains("自动"), "自动学习证据绝不能借导入写成明文");

    let exported = dispatch(&state, Request::ExportUser);
    assert_eq!(exported.user_entries, 1);
    assert!(exported.user.contains("你好"));
    assert!(!exported.user.contains("自动"));
    // 导入没有污染/清空自动通道:运行时词库仍保留两条。
    assert!(
        state.user.read().unwrap().len() >= 2,
        "导入不得覆盖自动记忆通道"
    );
    restore_local_appdata(previous);
}

/// R17D:导入先在临时 UserDict 解析;坏行整份拒绝,原文件与只读投影都不变。
#[test]
fn import_parse_failure_keeps_original_file_and_manual_projection() {
    let _guard = ENV_LOCK.lock().unwrap_or_else(|p| p.into_inner());
    let directory = tempfile::tempdir().expect("临时目录");
    let previous = set_local_appdata(directory.path());
    let path = directory.path().join("lueying").join("user.tsv");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let original = format!(
        "{}w\tyuan\t原\t3\t1\t0\t0\n",
        crate::user_store::PROFILE_HEADER
    );
    std::fs::write(&path, &original).unwrap();

    let state = crate::imp::visual_state();
    state
        .manual_overwrite_allowed
        .store(true, Ordering::Release);
    {
        let mut explicit = state
            .explicit_user
            .write()
            .unwrap_or_else(|p| p.into_inner());
        explicit.import("w\tyuan\t原\t3\t1\t0\t0\n");
    }
    let before = state
        .explicit_user
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .len();
    let reply = dispatch(
        &state,
        Request::ImportUser {
            // 第二行字段数不足,严格导入必须整份拒收。
            text: "w\thuai\t坏\t少数\n".into(),
        },
    );
    assert!(reply.ext.is_some_and(|ext| !ext.ok), "失败必须明确报错");
    assert_eq!(
        std::fs::read_to_string(&path).unwrap(),
        original,
        "原件一个字节都不动"
    );
    assert_eq!(
        state
            .explicit_user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .len(),
        before,
        "失败不得切换只读投影"
    );
    restore_local_appdata(previous);
}

/// R17L:关闭配置同步停收、清空所有引擎;记录还要求 Normal、焦点、写能力。
#[test]
fn typing_log_off_syncs_engines_and_recording_requires_normal_focus_and_write() {
    use lueying_memory::access::PrivacyState;
    use lueying_protocol::V6_PROTOCOL_VERSION;

    let state = crate::imp::visual_state();
    let session = 31;
    let grant = SessionGrant::new(7, V6_PROTOCOL_VERSION, CapabilitySet::SERVER_INTERNAL);
    let send = |request| dispatch_with_grant(&state, request, Some(grant));
    send(Request::Hello {
        session,
        host: "typing-gate.exe".into(),
    });
    send(normal_context(session, 1));
    {
        let handle = state.session(session).expect("会话");
        let s = handle.lock();
        assert!(s.typing_authorized(), "Normal + 焦点 + 写能力必须允许");
        assert_eq!(s.access.privacy, PrivacyState::Normal);
    }
    send(private_context(session, 2));
    {
        let handle = state.session(session).expect("会话");
        let s = handle.lock();
        assert!(!s.typing_authorized(), "Private 不得记录");
    }
    send(normal_context(session, 3));
    send(Request::Focus {
        session,
        focused: false,
    });
    {
        let handle = state.session(session).expect("会话");
        let s = handle.lock();
        assert!(!s.typing_authorized(), "失焦不得记录");
    }

    // 配置关闭:发送端停收,所有引擎的授权与待写句子同步清空。
    let mut cfg = state
        .config
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    cfg.typing_log = true;
    let _ = crate::imp::apply_config(&state, cfg.clone());
    cfg.typing_log = false;
    let report = crate::imp::apply_config(&state, cfg);
    assert!(!report.failed(), "关闭必须确认写屏障: {report:?}");
    assert!(!state.typing_tx.enabled());
    for (_, handle) in state.all_sessions() {
        let mut s = handle.lock();
        assert!(!s.engine.typing_log_grant().is_enabled());
        assert!(s.engine.take_typing_log().is_empty());
    }
}

/// Host 自报名称不能放宽应用策略:应用禁学取内核核实的映像名。
#[test]
fn self_reported_host_cannot_relax_verified_app_policy() {
    let state = crate::imp::visual_state();
    {
        let mut cfg = state.config.write().unwrap_or_else(|p| p.into_inner());
        cfg.apps.insert(
            "blocked.exe".into(),
            lueying_server::config::AppOverride {
                punct: None,
                learning: Some(false),
            },
        );
    }
    let session = 32;
    dispatch_hello_verified(
        &state,
        session,
        "notepad.exe".into(),
        Some("blocked.exe".into()),
        SessionGrant::new(
            7,
            lueying_protocol::V6_PROTOCOL_VERSION,
            CapabilitySet::SERVER_INTERNAL,
        ),
        state.incarnations.issue(),
        None,
    )
    .expect("Hello");
    let access = session_access(&state, session);
    assert_eq!(
        access.learning,
        lueying_memory::access::LearningMode::Disabled,
        "自报 notepad.exe 不能绕过 blocked.exe 的禁学"
    );
    assert!(!access.can_capture);
}

/// v6 动作表必须逐字段回查原文;字段不全/被改写一律拒绝。
#[test]
fn v6_action_table_rejects_incomplete_or_rewritten_fields() {
    use crate::pipe::policy::v6_reply_complete;
    use lueying_protocol::v6::{V6ActionKind, V6ConsumeUnit, V6PageTable};

    let reply = Reply {
        candidates: vec!["你".into(), "尼".into()],
        ..Reply::default()
    };
    let table = V6PageTable::build(1, 1, &reply).expect("动作表");
    assert_eq!(table.actions().len(), 2);
    let mut forged = table.actions()[0].clone();
    forged.text = "好".into();
    assert!(table.resolve(&forged).is_err(), "改写文本必须拒绝");
    let mut overflow = table.actions()[1].clone();
    overflow.byte_end = u64::MAX;
    assert!(table.resolve(&overflow).is_err(), "越界必须拒绝");
    let incomplete = Reply {
        candidates: vec![String::new()],
        ..Reply::default()
    };
    assert!(
        v6_reply_complete(&incomplete, 1, 1).is_err(),
        "空候选不能构造动作表"
    );
    assert!(matches!(table.actions()[0].kind, V6ActionKind::Pick));
    assert!(matches!(table.actions()[0].unit, V6ConsumeUnit::Utf16));
}

/// B 撤回:只推进共享可见代。返回推进后的可见代。
fn revoke_once(state: &crate::imp::State, counter: u64) -> u64 {
    let before = state.shared_memory.read_stamp().visible_gen;
    let control = state
        .shared_memory
        .enqueue_revoke(lueying_memory::event::CommitId {
            instance: 0x5eed,
            counter,
        });
    assert!(
        !matches!(
            control,
            lueying_server::memory_service::ServiceControl::FailedSafe
        ),
        "测试撤回必须走普通控制通路"
    );
    let after = state.shared_memory.read_stamp();
    assert!(after.visible_gen > before, "撤回首步必须同步推进可见代");
    after.visible_gen
}

/// A 持旧页、B 撤回,A 分别尝试读/选/封/发:各路径旧结果必须为 0。
///
/// 本用例刻意让 `revision` 不变、只有 `visible_gen` 前进,证明屏障不是
/// 靠候选版本号「碰巧」生效。
#[test]
fn revoked_page_yields_zero_on_read_select_seal_and_send() {
    let state = crate::imp::visual_state();
    let session = 41;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "revoke-old-page.exe".into(),
    });
    send(normal_context(session, 1));
    for key in ['n', 'i'] {
        let reply = send(Request::Key {
            session,
            key: KeyMsg::Letter(key),
        });
        assert!(!reply.candidates.is_empty(), "先要有一页活页");
    }
    let handle = state.session(session).expect("会话");
    let instance = handle.lock().incarnation;
    let live_before = state.shared_memory.read_stamp().visible_gen;
    let published_page = state
        .active_published()
        .expect("活页")
        .view
        .candidates
        .clone();
    assert!(!published_page.is_empty());

    // A 在撤回前拿到一页(两段式 prepare 成功,尚未 finish)。
    let prepared = handle
        .prepare(&state, instance, CapabilitySet::BASIC_INPUT)
        .expect("活页上 prepare 必须成功");
    assert_eq!(prepared.visible_gen(), live_before);
    assert!(prepared.frozen().is_some(), "prepare 必须冻结输入");
    assert!(prepared.base().is_some(), "prepare 必须生成基础页");
    assert_eq!(prepared.token().visible_gen(), live_before);
    assert!(
        prepared.deadline() > std::time::Instant::now(),
        "prepare 必须携带原始截止线"
    );
    assert!(!prepared.cancel().is_cancelled(), "prepare 必须携带取消源");
    let prepared_cancel = prepared.cancel().clone();
    let prepared_published = prepared.published();
    let prepared_reply = prepared.reply();
    let revision_before = handle.lock().engine.revision();
    record_cached_reply(&handle);

    // B 撤回。撤销写侧不取会话锁,也不改会话状态。
    let live_after = revoke_once(&state, 1);
    assert!(live_after > live_before);
    assert_eq!(
        handle.lock().engine.revision(),
        revision_before,
        "本用例要求 revision 不变、visible_gen 独变"
    );

    // 读:候选窗读到的页必须是 0。
    assert!(state.active_published().is_none(), "旧页读取结果必须为 0");

    // 封:撤回前 prepared 的旧页不得落地。这里必须先于任何会重新发布
    // 视图的请求,确保拒绝原因就是可见代,而不是发布序号被换过。
    let finished = prepared.finish(&state, None, prepared_published, prepared_reply);
    assert!(!finished.installed, "旧页不得封口");
    assert_eq!(
        finished.rejection,
        FinishRejection::VisibleGen,
        "{}",
        finished.rejection.label()
    );
    assert_eq!(finished.retired_len(), 0, "旧页不得换下任何页");
    assert!(prepared_cancel.is_cancelled(), "拒绝必须置位本次取消源");
    assert!(state.active_published().is_none(), "封口失败后仍然没有活页");

    // 配置刷新:会话还没重新同步过可见代时,同样不得把过期页盖成新代。
    let cfg = state
        .config
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    let _ = crate::imp::apply_config(&state, cfg);
    assert!(state.active_published().is_none(), "配置刷新不得复活旧页");
    assert!(handle.lock().page_gen.is_none(), "配置刷新不得重贴页身份");

    let sync = send(Request::Sync { session });
    assert!(sync.candidates.is_empty(), "旧页 Sync 不得发布候选");
    assert!(
        handle.lock().ui_reply.is_none(),
        "旧页上的缓存应答必须在取用时丢弃"
    );

    // 选:固定条与带版本点选都不能执行旧页动作。
    let old_page = handle.lock().view.candidates.clone();
    let picked = send(Request::Pick { session, slot: 0 });
    assert!(picked.commits.is_empty(), "旧页点选不得上屏");
    assert_eq!(
        handle.lock().view.candidates,
        old_page,
        "旧页点选不得改会话"
    );
    let picked_at = send(Request::PickAt {
        session,
        slot: 0,
        publication_revision: revision_before,
    });
    assert!(picked_at.commits.is_empty(), "旧页带版本点选不得上屏");
    assert!(picked_at.candidates.is_empty(), "旧页动作只能返回中性页");
    assert_eq!(handle.lock().view.candidates, old_page);

    // 发:旧页上的待发句子必须在发送前被丢弃。
    // visual_state 的落盘通道是 disabled;这里只打开配置闸门,让发送前
    // 的可见代检查成为唯一的拒绝原因。
    state
        .config
        .write()
        .unwrap_or_else(|p| p.into_inner())
        .typing_log = true;
    {
        let mut s = handle.lock();
        // 清掉撤回前留在引擎里的组合,再从干净的句首开始。
        let _ = s.engine.process(Key::Esc);
        s.engine.set_typing_log(true);
        for key in [Key::Letter('n'), Key::Letter('i'), Key::Enter] {
            s.engine.process(key);
        }
        // 先用同一串按键证明这套输入会收齐一句;再留一句待发句子。
        let probe = s.engine.take_typing_log();
        assert!(!probe.is_empty(), "同一串按键必须能收齐一句");
        for key in [Key::Letter('n'), Key::Letter('i'), Key::Enter] {
            s.engine.process(key);
        }
        let epoch_before = s.engine.typing_log_epoch();
        let queued_before = state.typing_tx.queued();
        send_typing(&state, &mut s);
        assert!(
            s.engine.typing_log_epoch() > epoch_before,
            "旧页发送前必须先停收并推进授权代"
        );
        assert!(!s.engine.typing_log_grant().is_enabled());
        assert!(s.engine.take_typing_log().is_empty(), "旧页句子必须被丢弃");
        assert_eq!(
            state.typing_tx.queued(),
            queued_before,
            "旧页句子不得进入落盘通道"
        );
        assert!(s.stale_pages > 0, "旧页拒绝必须有匿名计数");
    }
    state
        .config
        .write()
        .unwrap_or_else(|p| p.into_inner())
        .typing_log = false;
}

fn record_cached_reply(handle: &Arc<SessionHandle>) {
    handle.lock().ui_reply = Some(Reply {
        commits: vec!["你".into()],
        candidates: vec!["你".into()],
        ..Reply::default()
    });
}

/// 撤回首步不取会话锁:即使 A 的会话锁被占住(慢盘/长请求),可见代也
/// 必须先推进,旧页随后仍然被拒绝。
#[test]
fn revocation_first_step_never_waits_for_the_session_lock() {
    use std::time::{Duration, Instant};

    let state = crate::imp::visual_state();
    let session = 42;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "revoke-lock.exe".into(),
    });
    send(normal_context(session, 1));
    for key in ['n', 'i'] {
        send(Request::Key {
            session,
            key: KeyMsg::Letter(key),
        });
    }
    let handle = state.session(session).expect("会话");
    let instance = handle.lock().incarnation;
    let before = state.shared_memory.read_stamp().visible_gen;

    // 占住 A 的会话锁。撤回写侧不得取这把锁,否则这里会死锁/超时。
    let held = handle.lock();
    let shared = state.shared_memory.clone();
    let revoker = std::thread::spawn(move || {
        shared.enqueue_revoke(lueying_memory::event::CommitId {
            instance: 0x5eed,
            counter: 2,
        })
    });
    let deadline = Instant::now() + Duration::from_secs(2);
    let mut after = state.shared_memory.read_stamp();
    while after.visible_gen <= before && Instant::now() < deadline {
        std::thread::yield_now();
        after = state.shared_memory.read_stamp();
    }
    assert!(after.visible_gen > before, "撤回首步不得被会话锁/慢盘挡住");
    assert!(after.pending, "撤回首步之后才谈持久化");
    assert!(state.active_published().is_none(), "旧页读取仍然为 0");
    let control = revoker.join().expect("撤回线程");
    assert!(!matches!(
        control,
        lueying_server::memory_service::ServiceControl::FailedSafe
    ));
    drop(held);

    // 会话锁放开以后,旧页仍然不能 prepare。
    assert!(matches!(
        handle.prepare(&state, instance, CapabilitySet::BASIC_INPUT),
        Err(PrepareRejection::StalePage)
    ));

    // 让后台把删除痕迹整理完,避免影响同一进程里的其他用例。
    state.shared_memory.step_and_wait(64);
}

/// prepare/finish 正常路径:基础页落地一次,旧页随返回值离开会话锁。
#[test]
fn prepare_and_finish_install_one_base_page_and_take_the_old_page_out() {
    let state = crate::imp::visual_state();
    let session = 43;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "prepare-finish.exe".into(),
    });
    send(normal_context(session, 1));
    for key in ['n', 'i'] {
        send(Request::Key {
            session,
            key: KeyMsg::Letter(key),
        });
    }
    let handle = state.session(session).expect("会话");
    let instance = handle.lock().incarnation;
    let prepared = handle
        .prepare(&state, instance, CapabilitySet::BASIC_INPUT)
        .expect("prepare");
    let expected: Vec<String> = prepared
        .base()
        .expect("基础页")
        .page_identity(0, usize::MAX, 0)
        .actions
        .iter()
        .map(|action| action.text.clone())
        .collect();
    let published = prepared.published();
    let reply = prepared.reply();
    let mut finished = prepared.finish(&state, None, published, reply);
    assert!(finished.installed, "活页必须封口一次");
    assert_eq!(finished.rejection, FinishRejection::None);
    assert!(finished.reply.candidates == expected);
    assert!(finished.retired_len() > 0, "旧页必须随返回值离开临界区");
    let retired = finished.take_retired().expect("旧页");
    assert!(!retired.is_empty());
    assert_eq!(
        state.active_published().expect("新页可读").view.candidates,
        expected
    );
}

/// 私密切换:旧票、待确认、句流与神经状态一起清掉,旧页立即不可读。
#[test]
fn private_switch_clears_page_ticket_sentences_and_neural_state() {
    let state = crate::imp::visual_state();
    let session = 45;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "private-switch.exe".into(),
    });
    send(normal_context(session, 1));
    for key in ['n', 'i'] {
        send(Request::Key {
            session,
            key: KeyMsg::Letter(key),
        });
    }
    let handle = state.session(session).expect("会话");
    {
        let mut s = handle.lock();
        s.engine.set_typing_log(true);
        for key in "weixiao.".chars() {
            s.engine.process(Key::Letter(key));
        }
        s.ui_reply = Some(Reply {
            commits: vec!["你".into()],
            candidates: vec!["你".into()],
            ..Reply::default()
        });
        s.ticket = s.ticket.with_page(9).with_action_version(9);
    }
    send(private_context(session, 2));
    let mut s = handle.lock();
    assert!(s.private);
    assert!(s.page_gen.is_none(), "私密切换必须作废旧页");
    assert!(s.ui_reply.is_none(), "私密切换必须清掉缓存应答");
    assert_eq!(s.ticket.page_id, 0, "旧页票必须清掉");
    assert_eq!(s.ticket.action_version, 0, "旧动作版本必须清掉");
    assert!(!s.engine.typing_log_grant().is_enabled(), "句流必须停收");
    assert!(s.engine.take_typing_log().is_empty(), "待发句子必须清空");
    assert!(!s.access.can_use_neural_memory);
    drop(s);
    assert!(
        state.active_published().is_none(),
        "私密切换后旧页立即不可读"
    );
}

/// 旧页上的 ACK 不得学习:可见代前进以后整条拒绝,并清掉待确认摘要。
#[test]
fn ack_on_a_revoked_page_never_learns() {
    let state = crate::imp::visual_state();
    let session = 46;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "revoked-ack.exe".into(),
    });
    send(normal_context(session, 1));
    for key in ['n', 'i'] {
        send(Request::Key {
            session,
            key: KeyMsg::Letter(key),
        });
    }
    let handle = state.session(session).expect("会话");
    let index = {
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
    let user_revision = state
        .user
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .revision();
    let page_gen = handle.lock().page_gen;

    let live_after = revoke_once(&state, 3);
    assert!(live_after > page_gen.unwrap_or(0));
    send(Request::CommitAck(lueying_protocol::CommitAckBatch {
        session: meta.session,
        incarnation: meta.incarnation,
        focus_epoch: meta.focus_epoch,
        batch_id: meta.batch_id,
        outcomes,
    }));
    assert_eq!(handle.lock().stale_acks, 1, "旧页 ACK 必须整条拒绝");
    assert_eq!(
        state
            .user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .revision(),
        user_revision,
        "旧页 ACK 不得写入学习"
    );
}

/// v6 动作表与 R19C 的当前页身份同源:候选、页号、高亮逐项一致。
#[test]
fn v6_page_actions_are_built_from_the_current_page_identity() {
    let state = crate::imp::visual_state();
    let session = 47;
    let send = |request| dispatch(&state, request);
    send(Request::Hello {
        session,
        host: "v6-identity.exe".into(),
    });
    send(normal_context(session, 1));
    let mut reply = Reply::default();
    for key in ['n', 'i'] {
        reply = send(Request::Key {
            session,
            key: KeyMsg::Letter(key),
        });
    }
    let handle = state.session(session).expect("会话");
    let identity = handle
        .lock()
        .engine
        .current_page_identity()
        .expect("当前页身份");
    let expected: Vec<String> = identity
        .actions
        .iter()
        .map(|action| action.text.clone())
        .collect();
    assert_eq!(reply.candidates, expected, "v6 候选必须来自当前页身份");
    assert_eq!(reply.page, identity.page);
    assert_eq!(reply.page_size, identity.page_size);
    assert_eq!(reply.highlight, identity.highlight);
    let table = lueying_protocol::v6::V6PageTable::build(1, identity.action_version, &reply)
        .expect("动作表");
    assert_eq!(table.actions().len(), reply.candidates.len());
}

// ---------------------------------------------------------------------------
// R15X 端到端:真实 wire 编解码 → 生产 handle → 协调器/共享快照/封口/ACK
// ---------------------------------------------------------------------------

/// 真实 wire 编解码往返:出站编码(4 字节小端长度头 + postcard 体)→ 读帧
/// → 解码。所有用例都真的过一遍这条编解码,不直接构造内存对象。
fn through_wire<T>(value: &T) -> T
where
    T: serde::Serialize + serde::de::DeserializeOwned,
{
    let frame = lueying_protocol::encode(value).expect("wire 编码");
    let mut reader = std::io::Cursor::new(frame);
    let body = lueying_protocol::read_frame(&mut reader).expect("wire 读帧");
    lueying_protocol::decode::<T>(&body).expect("wire 解码")
}

/// 一条已上线会话:每个请求都走 wire 编解码 + 生产 handle(带已核 Arc)。
struct WireSession {
    session: u64,
    grant: SessionGrant,
    handle: Arc<SessionHandle>,
}

impl WireSession {
    fn hello(state: &State, session: u64, grant: SessionGrant, host: &str) -> Self {
        let request = through_wire(&Request::Hello {
            session,
            host: host.into(),
        });
        let reply = dispatch_with_grant(state, request, Some(grant));
        assert!(!reply.passthrough, "Hello 必须被受理");
        let handle = state.session(session).expect("会话已安装");
        Self {
            session,
            grant,
            handle,
        }
    }

    fn instance(&self) -> u64 {
        self.handle.lock().incarnation
    }

    fn send(&self, state: &State, request: Request) -> Reply {
        crate::imp::handle_with_grant_pinned(
            state,
            through_wire(&request),
            Some(self.grant),
            Arc::clone(&self.handle),
        )
    }

    /// 不带已核 Arc:模拟同一连接的下一条请求(重连后会被连接号挡住)。
    fn send_unpinned(&self, state: &State, request: Request) -> Reply {
        dispatch_with_grant(state, through_wire(&request), Some(self.grant))
    }
}

/// 私密上下文,左文带一条合成标记:任何发布/导出/回包里出现它都算外泄。
fn private_context_with_left(session: u64, epoch: u64, left: &str) -> Request {
    let Request::Context {
        session,
        mut payload,
    } = private_context(session, epoch)
    else {
        unreachable!()
    };
    payload.left = lueying_protocol::ContextText::Known(left.into());
    Request::Context { session, payload }
}

/// 打出一条真实提交批次:组合 "ni" → 点选「你」。
fn commit_once(session: &WireSession, state: &State) -> (Reply, lueying_protocol::CommitBatchMeta) {
    for key in ['n', 'i'] {
        session.send(
            state,
            Request::Key {
                session: session.session,
                key: KeyMsg::Letter(key),
            },
        );
    }
    let index = {
        let s = session.handle.lock();
        s.engine
            .candidates_detailed()
            .iter()
            .position(|candidate| candidate.text == "你")
            .expect("候选“你”")
    };
    let reply = session.send(
        state,
        Request::PickIndex {
            session: session.session,
            index,
        },
    );
    let meta = reply.commit_batch.clone().expect("v5 提交批次");
    (reply, meta)
}

fn ack_batch(
    meta: &lueying_protocol::CommitBatchMeta,
    reply: &Reply,
) -> lueying_protocol::CommitAckBatch {
    lueying_protocol::CommitAckBatch {
        session: meta.session,
        incarnation: meta.incarnation,
        focus_epoch: meta.focus_epoch,
        batch_id: meta.batch_id,
        outcomes: reply
            .commit_parts
            .iter()
            .filter(|part| part.commit_id.is_assigned())
            .map(|part| (part.commit_id, lueying_protocol::WireWriteProof::Applied))
            .collect(),
    }
}

/// 应答里第一份真实提交身份(测试只用它撤回)。
fn first_commit(reply: &Reply) -> lueying_protocol::WireCommitId {
    reply
        .commit_parts
        .iter()
        .map(|part| part.commit_id)
        .find(|id| id.is_assigned())
        .expect("真实提交必须带写回身份")
}

fn learned_revision(state: &State) -> u64 {
    state
        .user
        .read()
        .unwrap_or_else(|p| p.into_inner())
        .revision()
}

fn memory_event_count(state: &State) -> usize {
    state
        .memory_service
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .event_count()
}

/// 正例:授权读取、确认一次、撤回不可见、真实能力缩减。
#[test]
fn r15x_e2e_positive_authorized_read_confirm_once_withdraw_and_capability_reduction() {
    let state = crate::imp::visual_state();
    let first = WireSession::hello(&state, 61, SessionGrant::in_process(), "r15x-committer.exe");

    // 1) 授权读取:未知初态禁采;明确 Normal + 已授权才开放个人通道。
    let unknown = session_access(&state, 61);
    assert!(unknown.is_restricted(), "初始必须是未知/受限");
    assert!(!unknown.can_read_host && !unknown.can_capture);
    first.send(&state, normal_context(61, 1));
    let authorized = session_access(&state, 61);
    assert!(
        authorized.can_read_host,
        "授权读取:Normal 后必须能读宿主正文"
    );
    assert!(authorized.can_capture && authorized.can_expose && authorized.can_persist);
    assert!(authorized.can_use_neural_memory);

    // 2) 两次真实提交 + 写回证明,确认一次。
    let (first_reply, first_meta) = commit_once(&first, &state);
    let first_ack = ack_batch(&first_meta, &first_reply);
    assert!(!first_ack.outcomes.is_empty(), "真实提交必须带写回身份");
    first.send(&state, Request::CommitAck(first_ack.clone()));
    let second = WireSession::hello(&state, 62, SessionGrant::in_process(), "r15x-reader.exe");
    second.send(&state, normal_context(62, 1));
    let (second_reply, second_meta) = commit_once(&second, &state);
    second.send(
        &state,
        Request::CommitAck(ack_batch(&second_meta, &second_reply)),
    );
    state.shared_memory.step_and_wait(64);
    let learned_after_first = learned_revision(&state);
    let events_after_first = memory_event_count(&state);
    // 同一条批次再确认一次:必须幂等忽略,不得第二次学习。
    first.send(&state, Request::CommitAck(first_ack));
    state.shared_memory.step_and_wait(64);
    assert_eq!(
        learned_revision(&state),
        learned_after_first,
        "确认只能生效一次"
    );
    assert_eq!(
        memory_event_count(&state),
        events_after_first,
        "重复确认不得二次进入长期记忆"
    );

    // 3) 授权读取的第二重证据:已确认提交进了共享快照,并变成候选收益。
    //    共享快照已发布(修订号前进),候选池因此拿到个人收益。
    assert!(
        state.shared_memory.revision().0 > 0 || state.shared_memory.expose(),
        "确认后的个人记忆必须进入共享快照"
    );
    let reader = WireSession::hello(&state, 63, SessionGrant::in_process(), "r15x-third.exe");
    reader.send(&state, normal_context(63, 1));
    let gain_before = {
        for key in ['n', 'i'] {
            reader.send(
                &state,
                Request::Key {
                    session: 63,
                    key: KeyMsg::Letter(key),
                },
            );
        }
        let s = reader.handle.lock();
        let pool = s.engine.candidate_pool();
        let candidate = pool
            .iter()
            .find(|candidate| candidate.text == "你")
            .expect("长期记忆候选");
        s.engine.long_term_rollout().gain(&candidate.personal)
    };
    assert!(gain_before > 0.0, "授权读取必须真的读到已确认的个人记忆");

    // 4) 撤回不可见:真实提交身份撤回后,记忆与旧页同时消失。
    let prepared = first
        .handle
        .prepare(&state, first.instance(), CapabilitySet::BASIC_INPUT)
        .expect("活页上 prepare 必须成功");
    let published = prepared.published();
    let prepared_reply = prepared.reply();
    let cancel = prepared.cancel().clone();
    let before_gen = state.shared_memory.read_stamp().visible_gen;
    for wire_id in [first_commit(&first_reply), first_commit(&second_reply)] {
        let commit = lueying_server::commit_coordinator::commit_id(wire_id);
        assert!(
            !state
                .memory_service
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_revoked(commit),
            "撤回前不得提前登记"
        );
        let control = state.shared_memory.enqueue_revoke(commit);
        assert!(!matches!(
            control,
            lueying_server::memory_service::ServiceControl::FailedSafe
        ));
    }
    assert!(
        state.shared_memory.read_stamp().visible_gen > before_gen,
        "撤回必须同步推进可见代"
    );
    assert!(state.active_published().is_none(), "撤回后旧页读取必须为 0");
    let finished = prepared.finish(&state, None, published, prepared_reply);
    assert!(!finished.installed, "撤回后旧页不得封口");
    assert_eq!(
        finished.rejection,
        FinishRejection::VisibleGen,
        "{}",
        finished.rejection.label()
    );
    assert!(cancel.is_cancelled(), "拒绝必须置位本次取消源");
    let sync = first.send(&state, Request::Sync { session: 61 });
    assert!(sync.candidates.is_empty(), "撤回后 Sync 不得发布候选");
    assert!(first.handle.lock().ui_reply.is_none());
    state.shared_memory.step_and_wait(64);
    for wire_id in [first_commit(&first_reply), first_commit(&second_reply)] {
        let commit = lueying_server::commit_coordinator::commit_id(wire_id);
        assert!(
            state
                .memory_service
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .is_revoked(commit),
            "撤回后的提交必须在墓碑里"
        );
    }
    let gain_after = {
        reader.send(&state, normal_context(63, 2));
        for key in ['n', 'i'] {
            reader.send(
                &state,
                Request::Key {
                    session: 63,
                    key: KeyMsg::Letter(key),
                },
            );
        }
        let s = reader.handle.lock();
        let pool = s.engine.candidate_pool();
        let candidate = pool
            .iter()
            .find(|candidate| candidate.text == "你")
            .expect("长期记忆候选");
        s.engine.long_term_rollout().gain(&candidate.personal)
    };
    assert_eq!(gain_after, 0.0, "撤回后不得再从个人记忆取分");

    // 5) 真实能力缩减:受限授权只拿基础输入,个人能力一次都不能出现。
    let restricted = WireSession::hello(
        &state,
        64,
        SessionGrant::basic_only(2, lueying_protocol::PROTOCOL_VERSION),
        "r15x-restricted.exe",
    );
    let mut typing = Reply::default();
    for key in ['n', 'i'] {
        typing = restricted.send(
            &state,
            Request::Key {
                session: 64,
                key: KeyMsg::Letter(key),
            },
        );
    }
    assert_eq!(typing.preedit, "ni", "受限宿主必须能安全基础打字");
    assert!(!typing.passthrough);
    restricted.send(&state, normal_context(64, 1));
    let reduced = session_access(&state, 64);
    assert!(!reduced.can_read_host && !reduced.can_capture && !reduced.can_persist);
    assert!(!reduced.can_expose && !reduced.can_use_neural_memory);
    assert_eq!(
        restricted.handle.lock().ticket.capability_mask,
        CapabilitySet::BASIC_INPUT,
        "真实能力缩减必须体现在票据上"
    );
    let revision = learned_revision(&state);
    restricted.send(
        &state,
        Request::CommitAck(lueying_protocol::CommitAckBatch {
            session: 64,
            ..lueying_protocol::CommitAckBatch::default()
        }),
    );
    assert_eq!(
        learned_revision(&state),
        revision,
        "受限宿主不能借 ACK 写入学习"
    );
}

/// 请求入口只走两段式封页:重算后的页恰好由 `finish` 落地一次,增强恒为 0。
#[test]
fn r15x_e2e_every_rerank_publishes_exactly_one_sealed_base_page() {
    let state = crate::imp::visual_state();
    let session = 65;
    let client = WireSession::hello(&state, session, SessionGrant::in_process(), "r15x-seal.exe");
    client.send(&state, normal_context(session, 1));
    let serial_before = client.handle.page_meta().serial;
    let reply = client.send(
        &state,
        Request::Key {
            session,
            key: KeyMsg::Letter('n'),
        },
    );
    assert!(!reply.candidates.is_empty(), "基础键必须照常出候选");
    assert!(
        client.handle.page_meta().serial > serial_before,
        "重算后的页必须由 finish 发布"
    );
    let identity = client
        .handle
        .lock()
        .engine
        .current_page_identity()
        .expect("已封页身份");
    assert!(!identity.enhanced, "生产没有可取消评分内核,增强必须为 0");
    let audit = state.transactions.audit();
    assert!(audit.sealed_base >= 1, "{audit:?}");
    assert_eq!(audit.sealed_enhanced, 0, "旧增强路径不得复活:{audit:?}");
    assert!(audit.is_clean(), "{audit:?}");
    // 已封页回包与引擎当前页身份逐项一致。
    let expected: Vec<String> = identity
        .actions
        .iter()
        .map(|action| action.text.clone())
        .collect();
    assert_eq!(reply.candidates, expected);
    assert_eq!(reply.page, identity.page);
    assert_eq!(reply.highlight, identity.highlight);
    // 两段式封页真的跑过,且增强恒为 0。
    let prepared = crate::sync_rerank::prepared_audit();
    assert!(prepared.runs >= 1, "{prepared:?}");
    assert_eq!(prepared.enhanced, 0, "{prepared:?}");
    assert!(prepared.is_clean(), "{prepared:?}");
}

/// 负例:旧连接 Goodbye 与新 Hello 交错,新会话绝不能被旧连接删掉。
#[test]
fn r15x_e2e_negative_old_goodbye_never_removes_the_new_session() {
    let state = crate::imp::visual_state();
    let internal = CapabilitySet::SERVER_INTERNAL;
    for round in 0..16u64 {
        let session = 70 + round;
        let old = WireSession::hello(
            &state,
            session,
            SessionGrant::new(1, lueying_protocol::V6_PROTOCOL_VERSION, internal),
            "r15x-old.exe",
        );
        let old_instance = old.instance();
        let new = WireSession::hello(
            &state,
            session,
            SessionGrant::new(2, lueying_protocol::V6_PROTOCOL_VERSION, internal),
            "r15x-new.exe",
        );
        assert_ne!(old_instance, new.instance(), "重连必须换实例号");
        // 旧连接的下一条请求(不带已核 Arc):连接号已换,必须直通。
        let stale = old.send_unpinned(
            &state,
            Request::Key {
                session,
                key: KeyMsg::Letter('n'),
            },
        );
        assert!(stale.passthrough, "旧连接的键必须直通");
        // 旧连接的已核 Arc:只能操作已下线的旧实例,不能碰新会话。
        old.send(
            &state,
            Request::Key {
                session,
                key: KeyMsg::Letter('n'),
            },
        );
        assert!(
            state
                .session(session)
                .expect("新会话仍在")
                .lock()
                .engine
                .composition()
                .is_none(),
            "旧实例不得改动新会话"
        );
        // 旧连接 Goodbye 与新 Hello 交错:新会话必须仍在。
        old.send(&state, Request::Goodbye { session });
        assert!(
            state.session(session).is_some(),
            "旧 Goodbye 不得删掉新会话"
        );
        assert_eq!(new.instance(), new.handle.lock().incarnation);
        let reply = new.send(
            &state,
            Request::Key {
                session,
                key: KeyMsg::Letter('n'),
            },
        );
        assert!(!reply.passthrough, "新会话必须继续工作");
        assert_eq!(reply.preedit, "n");
        // 旧连接已经下线:它的下一条请求只能在已核实例上被拒。
        let after = old.send_unpinned(
            &state,
            Request::Key {
                session,
                key: KeyMsg::Letter('i'),
            },
        );
        assert!(after.passthrough, "下线后的旧连接仍然直通");
    }
}

/// 负例:迟 ACK 与旧选项(旧协议能力上限)都不能学习。
#[test]
fn r15x_e2e_negative_late_ack_and_old_options_never_learn() {
    let state = crate::imp::visual_state();
    let session = 66;
    let client = WireSession::hello(&state, session, SessionGrant::in_process(), "r15x-late.exe");
    client.send(&state, normal_context(session, 1));
    let (reply, meta) = commit_once(&client, &state);
    let ack = ack_batch(&meta, &reply);
    let learned = learned_revision(&state);
    // 撤回先把可见代推过去,ACK 之后到达:整条拒绝,绝不学习。
    revoke_once(&state, 66);
    client.send(&state, Request::CommitAck(ack));
    assert_eq!(
        client.handle.lock().stale_acks,
        1,
        "迟 ACK 必须计入旧页拒绝"
    );
    assert_eq!(learned_revision(&state), learned, "迟 ACK 不得写入学习");

    // 旧选项:v4 连接即使被错误构造了个人/管理位,也只能拿到基础输入。
    let legacy = WireSession::hello(
        &state,
        67,
        SessionGrant::new(
            7,
            lueying_protocol::V4_PROTOCOL_VERSION,
            CapabilitySet::SERVER_INTERNAL,
        ),
        "r15x-legacy.exe",
    );
    assert_eq!(
        legacy.handle.lock().ticket.capability_mask,
        CapabilitySet::BASIC_INPUT,
        "旧协议能力上限必须压到基础输入"
    );
    assert!(!legacy.handle.lock().grant.can_read_personal());
    legacy.send(&state, normal_context(67, 1));
    let access = session_access(&state, 67);
    assert!(!access.can_read_host && !access.can_capture && !access.can_persist);
    let mut typing = Reply::default();
    for key in ['n', 'i'] {
        typing = legacy.send(
            &state,
            Request::Key {
                session: 67,
                key: KeyMsg::Letter(key),
            },
        );
    }
    assert_eq!(typing.preedit, "ni", "旧选项仍然只能安全打字");
}

/// 负例:撤销卡在保存时只准 fail-safe,退出失败不准冒充物理删除。
#[test]
fn r15x_e2e_negative_revoke_stuck_at_save_and_failed_exit_never_overclaim() {
    let state = crate::imp::visual_state();
    let before = state.shared_memory.read_stamp().visible_gen;
    state
        .memory_service
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .set_control_path_available(false);
    let control = state
        .shared_memory
        .enqueue_revoke(lueying_memory::event::CommitId {
            instance: 0x15c,
            counter: 9,
        });
    assert!(
        matches!(
            control,
            lueying_server::memory_service::ServiceControl::FailedSafe
        ),
        "保存通路不可用时撤销必须 fail-safe"
    );
    let stamp = state.shared_memory.read_stamp();
    assert!(stamp.visible_gen > before, "撤销必须先推进可见代");
    assert!(stamp.pending, "撤销只证明进程内生效");
    state
        .memory_service
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .set_control_path_available(true);

    // 退出失败:回执 saved=false 时绝不能声称物理删除,且重复退出只等一次。
    dispatch(&state, Request::Shutdown);
    let receipt = state
        .shutdown_receipt
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .expect("退出必须有唯一回执");
    assert!(
        receipt.durable_watermark <= receipt.process_watermark,
        "耐久水位不得超过进程水位"
    );
    if !receipt.saved {
        assert_ne!(
            deletion_level(&receipt),
            lueying_protocol::v6::V6DeletionLevel::Physical,
            "没有保存回执不得声称物理删除"
        );
    }
    assert!(
        receipt.visible_gen >= before,
        "退出回执必须带上重启时会读到的可见代"
    );
    dispatch(&state, Request::Shutdown);
    let again = state
        .shutdown_receipt
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .expect("退出回执唯一");
    assert_eq!(again, receipt, "重复退出必须复用同一份回执");
    assert!(shutdown_ready(), "退出收尾必须已就绪");
}

/// 核心回归:合成的私密标记在回包、导出、发布视图与共享快照里外泄 0。
#[test]
fn r15x_e2e_private_marker_never_leaks_into_replies_exports_or_snapshot() {
    const MARKER: &str = "R15X私密标记";
    let state = crate::imp::visual_state();
    let session = 68;
    let client = WireSession::hello(
        &state,
        session,
        SessionGrant::in_process(),
        "r15x-private.exe",
    );
    client.send(&state, normal_context(session, 1));
    client.send(&state, private_context_with_left(session, 2, MARKER));
    assert!(client.handle.lock().private, "私密上下文必须立即收紧");
    let revision = learned_revision(&state);
    let events = memory_event_count(&state);

    let mut replies = Vec::new();
    for key in ['n', 'i', 'h', 'a', 'o'] {
        replies.push(client.send(
            &state,
            Request::Key {
                session,
                key: KeyMsg::Letter(key),
            },
        ));
    }
    replies.push(client.send(&state, Request::Sync { session }));
    replies.push(client.send(&state, Request::ExportUser));

    for reply in &replies {
        assert!(!reply.preedit.contains(MARKER), "私密标记不得进内联文本");
        assert!(
            !reply.candidates.iter().any(|text| text.contains(MARKER)),
            "私密标记不得进候选"
        );
        assert!(
            !reply.commits.iter().any(|text| text.contains(MARKER)),
            "私密标记不得进上屏"
        );
        assert!(!reply.user.contains(MARKER), "私密标记不得进导出");
    }
    if let Some(published) = state.active_published() {
        assert!(!published.view.preedit.contains(MARKER));
        assert!(
            !published
                .view
                .candidates
                .iter()
                .any(|text| text.contains(MARKER)),
            "发布视图不得带私密标记"
        );
    }
    assert!(
        !state
            .explicit_user
            .read()
            .unwrap_or_else(|p| p.into_inner())
            .export()
            .contains(MARKER),
        "私密标记不得进显式词库"
    );
    assert_eq!(learned_revision(&state), revision, "私密输入不得写入学习");
    state.shared_memory.step_and_wait(64);
    assert_eq!(
        memory_event_count(&state),
        events,
        "私密输入不得进入长期记忆事件流"
    );
    // 重启水位:共享快照的可见代只能单调,不会被私密输入推进。
    let stamp = state.shared_memory.read_stamp();
    assert!(stamp.visible_gen >= client.handle.lock().memory_visible_gen);
    assert_eq!(stamp.visible_gen, state.shared_memory.visible_generation());
}

// ---------------------------------------------------------------------------
// H0:真实封页入口的增强计数基线
//
// H0 保留无模型真实入口与可控评分器两组对照。H1 另用纯批次驱动真实入口。
// 记录与评分器只存在于测试构建;线程局部,并行用例互不污染。
// ---------------------------------------------------------------------------

use lueying_ranking::{CandidateId, ScoreRequest};

/// H0 用的极小词典:ni → 你/尼,hao → 好/号。
fn h0_state() -> Arc<State> {
    let mut state = crate::imp::visual_state();
    let (dict, bad) =
        Dictionary::from_text("你\t1000\tni\n尼\t100\tni\n好\t1000\thao\n号\t100\thao\n");
    assert_eq!(bad, 0);
    Arc::get_mut(&mut state).expect("新状态独占").dict = Arc::new(dict);
    state
}

/// H0 会话上线:Hello + 明确非私密上下文(否则基础页根本不封)。
fn h0_session(state: &Arc<State>, session: u64, host: &str) -> WireSession {
    let client = WireSession::hello(state, session, SessionGrant::in_process(), host);
    client.send(state, normal_context(session, 1));
    client
}

fn h0_key(state: &Arc<State>, client: &WireSession, key: KeyMsg) -> Reply {
    client.send(
        state,
        Request::Key {
            session: client.session,
            key,
        },
    )
}

/// 轮询入口:只暴露已经封口的页,用来把锁外封页的结果投影成回包。
fn h0_sync(state: &Arc<State>, client: &WireSession) -> Reply {
    client.send(
        state,
        Request::Sync {
            session: client.session,
        },
    )
}

/// 与生产 seal_prepared_page 同构的两段式装配。
///
/// 生产那一行的评分内核是字面量 None(本包禁止改);这里的测试装置只有在
/// 显式安装评分器/记录之后才接管,没有装置时执行的仍是生产那一行。
fn h0_seal(state: &Arc<State>, client: &WireSession) -> crate::sync_rerank::PreparedRun {
    let instance = client.instance();
    let prepared = client
        .handle
        .prepare(state, instance, CapabilitySet::BASIC_INPUT)
        .expect("活页上 prepare 必须成功");
    match crate::sync_rerank::entry_test_seam(state, &client.handle, prepared) {
        Ok(run) => run,
        Err(prepared) => crate::sync_rerank::run_prepared(state, prepared, None),
    }
}

/// 逻辑时钟守卫:钉住本线程预算刻度,离开作用域立刻恢复真实时钟。
struct H0Clock(Option<Instant>);

impl H0Clock {
    fn at(instant: Instant) -> Self {
        Self(crate::sync_rerank::freeze_entry_clock(instant))
    }
}

impl Drop for H0Clock {
    fn drop(&mut self) {
        crate::sync_rerank::restore_entry_clock(self.0);
    }
}

/// 最终绝对截止线覆盖守卫。
struct H0Deadline(Option<Instant>);

impl H0Deadline {
    fn set(deadline: Instant) -> Self {
        Self(crate::sync_rerank::override_entry_deadline(deadline))
    }
}

impl Drop for H0Deadline {
    fn drop(&mut self) {
        crate::sync_rerank::restore_entry_deadline(self.0);
    }
}

/// 评分交回之后的一次性注入点守卫。
struct H0AfterScore;

impl Drop for H0AfterScore {
    fn drop(&mut self) {
        crate::sync_rerank::disarm_entry_after_score();
    }
}

/// 入口装置守卫:卸下评分器 / 停止记录,panic 时也不留给后续用例。
struct H0Seam {
    scorer: bool,
    recording: bool,
}

impl H0Seam {
    fn recording() -> Self {
        crate::sync_rerank::clear_entry_runs();
        crate::sync_rerank::start_entry_recording();
        Self {
            scorer: false,
            recording: true,
        }
    }

    fn scoring_and_recording<F>(scorer: F) -> Self
    where
        F: FnMut(&ScoreRequest, &CancelToken) -> Option<Vec<(CandidateId, f64)>> + 'static,
    {
        crate::sync_rerank::clear_entry_runs();
        crate::sync_rerank::install_entry_scorer(scorer);
        crate::sync_rerank::start_entry_recording();
        Self {
            scorer: true,
            recording: true,
        }
    }
}

impl Drop for H0Seam {
    fn drop(&mut self) {
        if self.scorer {
            crate::sync_rerank::clear_entry_scorer();
        }
        if self.recording {
            crate::sync_rerank::stop_entry_recording();
        }
    }
}

/// 可控评分内核:「尼」「号」第一,「你」「好」最后,其余保持 0。
fn h0_favor_second(request: &ScoreRequest) -> Option<Vec<(CandidateId, f64)>> {
    Some(
        request
            .candidates
            .iter()
            .map(|candidate| {
                let score = match candidate.text.as_str() {
                    "尼" | "号" => 1_000.0,
                    "你" | "好" => -1_000.0,
                    _ => 0.0,
                };
                (candidate.id, score)
            })
            .collect(),
    )
}

/// 已封页必须同时满足:回包、入口句柄发布页、读者可读页、引擎页身份逐项一致。
fn h0_assert_page(state: &Arc<State>, client: &WireSession, reply: &Reply) {
    let identity = client
        .handle
        .lock()
        .engine
        .current_page_identity()
        .expect("重算后的请求必须有页身份");
    let expected: Vec<String> = identity
        .actions
        .iter()
        .map(|action| action.text.clone())
        .collect();
    assert_eq!(reply.candidates, expected, "回包必须来自已封页身份");
    assert_eq!(reply.page, identity.page);
    assert_eq!(reply.page_size, identity.page_size);
    assert_eq!(reply.highlight, identity.highlight);
    assert_eq!(
        client.handle.published().view.candidates,
        expected,
        "入口句柄发布页必须与引擎页一致"
    );
    assert_eq!(
        state
            .live_published(client.session)
            .expect("活页可读")
            .view
            .candidates,
        expected,
        "读者取到的页必须与引擎页一致"
    );
}

/// 计数对照:真实封页入口在没有评分内核时增强恰好 0 次。
#[test]
fn h0_real_seal_entry_without_a_scorer_seals_base_only() {
    let state = h0_state();
    let session = 9101;
    let client = h0_session(&state, session, "h0-entry-count.exe");
    let _clock = H0Clock::at(Instant::now());

    // (1) 真实入口:dispatch 的每一条重算请求都由生产 seal_prepared_page 封页。
    for key in [
        KeyMsg::Letter('n'),
        KeyMsg::Letter('i'),
        KeyMsg::Backspace,
        KeyMsg::Letter('i'),
    ] {
        let reply = h0_key(&state, &client, key);
        let identity = client
            .handle
            .lock()
            .engine
            .current_page_identity()
            .expect("每条重算后的请求都必须有一页身份");
        assert!(!identity.enhanced, "None 入口不得换增强页");
        h0_assert_page(&state, &client, &reply);
        assert!(!reply.candidates.is_empty(), "基础键必须照常出候选");
    }
    assert!(
        crate::sync_rerank::entry_runs().is_empty(),
        "没有装置时不得接管真实入口"
    );
    let txn = state.transactions.audit();
    assert_eq!(
        txn.sealed_base, 4,
        "真实入口四次封页必须全是基础页: {txn:?}"
    );
    assert_eq!(txn.sealed_enhanced, 0, "真实入口增强必须为 0: {txn:?}");
    assert!(txn.is_clean(), "{txn:?}");

    // (2) 同一帧上逐次核对 None 装配的结论码:只装记录器,不装评分器。
    let seam = H0Seam::recording();
    let run = h0_seal(&state, &client);
    let reply = h0_sync(&state, &client);
    let runs = crate::sync_rerank::entry_runs();
    drop(seam);

    assert!(run.installed && !run.enhanced, "{run:?}");
    assert!(!run.scored, "{run:?}");
    assert!(run.published_identity_ok, "{run:?}");
    assert_eq!(runs.len(), 1, "一次两段式封页只记录一条: {runs:?}");
    let record = &runs[0];
    assert_eq!(record.session, session);
    assert_eq!(record.instance, client.instance());
    assert_eq!(record.verdict, "base", "{record:?}");
    assert_eq!(record.rejection, "none", "{record:?}");
    assert!(record.installed && !record.enhanced, "{record:?}");
    assert!(!record.scored && !record.score_on_time, "{record:?}");
    assert!(record.published_identity_ok, "{record:?}");
    assert!(record.retired_len > 0, "{record:?}");
    assert!(record.engine_live && !record.engine_enhanced, "{record:?}");
    assert!(
        record.engine_token_matches,
        "封页令牌必须是本次令牌: {record:?}"
    );
    assert_eq!(record.engine_candidates, reply.candidates);
    assert_eq!(record.published_candidates, reply.candidates);
    assert_eq!(
        record.readable_candidates.as_ref(),
        Some(&reply.candidates),
        "{record:?}"
    );
    assert_eq!(record.engine_page, reply.page);
    assert_eq!(record.engine_page_size, reply.page_size);
    assert_eq!(record.engine_highlight, reply.highlight);
    h0_assert_page(&state, &client, &reply);

    let txn = state.transactions.audit();
    assert_eq!(txn.sealed_base, 5, "真实入口 4 次 + 同构装配 1 次: {txn:?}");
    assert_eq!(txn.sealed_enhanced, 0, "None 装配增强必须为 0: {txn:?}");
    assert!(txn.is_clean(), "{txn:?}");
    let audit = crate::sync_rerank::prepared_audit();
    assert_eq!(audit.late_enhanced, 0, "{audit:?}");
    assert_eq!(audit.partial_writes, 0, "{audit:?}");
    assert_eq!(audit.double_seal, 0, "{audit:?}");
    assert!(audit.is_clean(), "{audit:?}");
}

/// 正控:给定合法评分器时,同一帧恰好一次可见增强,页身份三处一致。
#[test]
fn h0_controllable_scorer_enhances_exactly_once_on_the_same_frame() {
    let state = h0_state();
    let session = 9102;
    let client = h0_session(&state, session, "h0-entry-positive.exe");
    let _clock = H0Clock::at(Instant::now());

    // 真实入口先封出这一帧的基础页(ni → 你 第一)。
    h0_key(&state, &client, KeyMsg::Letter('n'));
    let base = h0_key(&state, &client, KeyMsg::Letter('i'));
    assert_eq!(base.candidates[0], "你", "基础页必须保持原顺序");

    // 同一帧、同一条装配,只把评分内核换成可控实现:只允许这一次增强。
    let calls = Arc::new(AtomicU64::new(0));
    let seam = H0Seam::scoring_and_recording({
        let calls = Arc::clone(&calls);
        move |request: &ScoreRequest, cancel: &CancelToken| {
            calls.fetch_add(1, Ordering::Relaxed);
            assert!(!cancel.is_cancelled(), "正控不得在评分前被取消");
            h0_favor_second(request)
        }
    });
    let run = h0_seal(&state, &client);
    let reply = h0_sync(&state, &client);
    let runs = crate::sync_rerank::entry_runs();
    drop(seam);

    assert!(run.installed && run.enhanced, "{run:?}");
    assert!(run.published_identity_ok, "{run:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 1, "评分器必须恰好调用一次");
    assert_eq!(runs.len(), 1, "一次两段式封页只记录一条: {runs:?}");
    let record = &runs[0];
    assert_eq!(record.session, session);
    assert_eq!(record.verdict, "enhanced", "{record:?}");
    assert_eq!(record.rejection, "none", "{record:?}");
    assert!(record.installed && record.enhanced, "{record:?}");
    assert!(
        record.scored && record.score_on_time,
        "评分必须按时交回: {record:?}"
    );
    assert!(record.published_identity_ok, "{record:?}");
    assert!(record.engine_live && record.engine_enhanced, "{record:?}");
    assert!(
        record.engine_token_matches,
        "增强页必须属于本次令牌: {record:?}"
    );
    assert_eq!(reply.candidates[0], "尼", "增强必须真的换到用户可见的页");
    h0_assert_page(&state, &client, &reply);
    assert_eq!(record.engine_candidates, reply.candidates);
    assert_eq!(record.published_candidates, reply.candidates);
    assert_eq!(
        record.readable_candidates.as_ref(),
        Some(&reply.candidates),
        "{record:?}"
    );
    assert_eq!(record.engine_page, reply.page);
    assert_eq!(record.engine_page_size, reply.page_size);
    assert_eq!(record.engine_highlight, reply.highlight);
    assert_eq!(
        base.page_size, reply.page_size,
        "同一帧的页容量不得因增强而改变"
    );
    assert_ne!(
        base.candidates[0], reply.candidates[0],
        "增强必须真的换到不同的首位"
    );

    // 恰好一次:卸下评分器后再封同一帧,必须回到基础页且不再调用内核。
    let run = h0_seal(&state, &client);
    let reply = h0_sync(&state, &client);
    assert!(run.installed && !run.enhanced, "{run:?}");
    assert!(!run.scored, "{run:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 1, "卸下之后不得再调用内核");
    assert_eq!(reply.candidates[0], "你", "卸下评分器后必须回到基础页");
    h0_assert_page(&state, &client, &reply);
    let txn = state.transactions.audit();
    assert_eq!(txn.sealed_enhanced, 1, "增强必须恰好一次: {txn:?}");
    assert_eq!(
        txn.sealed_base, 3,
        "n/ni 两次真实入口 + 最后一次基础页: {txn:?}"
    );
    assert!(txn.is_clean(), "{txn:?}");
    let audit = crate::sync_rerank::prepared_audit();
    assert_eq!(audit.late_enhanced, 0, "{audit:?}");
    assert_eq!(audit.partial_writes, 0, "{audit:?}");
    assert_eq!(audit.published_mismatch, 0, "{audit:?}");
    assert!(audit.is_clean(), "{audit:?}");
}

/// 负控(超时/迟到):评分按时交回,但最终门禁越线 → 只封基础页,零迟到写入。
#[test]
fn h0_late_enhancement_after_the_deadline_never_writes() {
    let state = h0_state();
    let session = 9103;
    let client = h0_session(&state, session, "h0-entry-late.exe");
    let _clock = H0Clock::at(Instant::now());
    h0_key(&state, &client, KeyMsg::Letter('n'));
    h0_key(&state, &client, KeyMsg::Letter('i'));

    let deadline = Instant::now() + Duration::from_secs(30);
    let _deadline = H0Deadline::set(deadline);
    let late = deadline + Duration::from_secs(1);
    crate::sync_rerank::arm_entry_after_score(move || crate::sync_rerank::set_entry_clock(late));
    let _hook = H0AfterScore;
    let crossed_before = crate::sync_rerank::prepared_audit().deadline_crossed;
    let calls = Arc::new(AtomicU64::new(0));
    let seam = H0Seam::scoring_and_recording({
        let calls = Arc::clone(&calls);
        move |request: &ScoreRequest, cancel: &CancelToken| {
            calls.fetch_add(1, Ordering::Relaxed);
            assert!(!cancel.is_cancelled());
            h0_favor_second(request)
        }
    });
    let run = h0_seal(&state, &client);
    let reply = h0_sync(&state, &client);
    let runs = crate::sync_rerank::entry_runs();
    drop(seam);

    assert!(run.installed && !run.enhanced, "迟到增强不得落地: {run:?}");
    assert_eq!(runs.len(), 1, "{runs:?}");
    let record = &runs[0];
    assert_eq!(record.verdict, "base_over_deadline", "{record:?}");
    assert_eq!(record.rejection, "none", "{record:?}");
    assert!(record.installed && !record.enhanced, "{record:?}");
    assert!(
        record.scored && record.score_on_time,
        "评分必须按时交回: {record:?}"
    );
    assert!(record.final_over_deadline, "{record:?}");
    assert!(record.published_identity_ok, "{record:?}");
    assert!(record.engine_live && !record.engine_enhanced, "{record:?}");
    assert!(record.engine_token_matches, "{record:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 1, "评分只提交一次");
    assert_eq!(reply.candidates[0], "你", "越线只封基础页");
    assert_eq!(record.engine_candidates, reply.candidates);
    assert_eq!(record.published_candidates, reply.candidates);
    h0_assert_page(&state, &client, &reply);

    let audit = crate::sync_rerank::prepared_audit();
    assert!(
        audit.deadline_crossed > crossed_before,
        "越线必须被如实计数: {audit:?}"
    );
    assert_eq!(audit.late_enhanced, 0, "迟到增强必须是 0: {audit:?}");
    assert_eq!(audit.partial_writes, 0, "{audit:?}");
    assert!(audit.is_clean(), "{audit:?}");
    let txn = state.transactions.audit();
    assert_eq!(txn.sealed_enhanced, 0, "{txn:?}");
    assert_eq!(txn.sealed_base, 3, "{txn:?}");
    assert!(txn.is_clean(), "{txn:?}");
}

/// 负控(取消):锁外等待期间取消源置位 → 回包再合法也不得升级。
#[test]
fn h0_cancellation_during_the_lock_free_wait_seals_base_only() {
    let state = h0_state();
    let session = 9104;
    let client = h0_session(&state, session, "h0-entry-cancel.exe");
    let _clock = H0Clock::at(Instant::now());
    h0_key(&state, &client, KeyMsg::Letter('n'));
    h0_key(&state, &client, KeyMsg::Letter('i'));

    let cancelled_before = crate::sync_rerank::prepared_audit().cancelled;
    let seam =
        H0Seam::scoring_and_recording(move |request: &ScoreRequest, cancel: &CancelToken| {
            // 隐私收紧/新键到达:取消源置位,本次回包不得再构增强页。
            cancel.cancel();
            assert!(cancel.is_cancelled());
            h0_favor_second(request)
        });
    let run = h0_seal(&state, &client);
    let reply = h0_sync(&state, &client);
    let runs = crate::sync_rerank::entry_runs();
    drop(seam);

    assert!(run.installed && !run.enhanced, "{run:?}");
    assert_eq!(runs.len(), 1, "{runs:?}");
    let record = &runs[0];
    assert_eq!(record.verdict, "base", "{record:?}");
    assert_eq!(record.rejection, "none", "{record:?}");
    assert!(record.installed && !record.enhanced, "{record:?}");
    assert!(record.scored, "取消前必须真的进过评分: {record:?}");
    assert!(!record.engine_enhanced, "{record:?}");
    assert!(record.engine_token_matches, "{record:?}");
    assert!(record.published_identity_ok, "{record:?}");
    assert_eq!(reply.candidates[0], "你", "取消只能封基础页");
    assert_eq!(record.engine_candidates, reply.candidates);
    h0_assert_page(&state, &client, &reply);

    let audit = crate::sync_rerank::prepared_audit();
    assert!(
        audit.cancelled > cancelled_before,
        "取消必须被如实计数: {audit:?}"
    );
    assert_eq!(audit.late_enhanced, 0, "{audit:?}");
    assert_eq!(audit.partial_writes, 0, "{audit:?}");
    assert!(audit.is_clean(), "{audit:?}");
    let txn = state.transactions.audit();
    assert_eq!(txn.sealed_enhanced, 0, "{txn:?}");
    assert_eq!(txn.sealed_base, 3, "{txn:?}");
    assert!(txn.is_clean(), "{txn:?}");
}

/// 负控(代际切换):评分期间同一会话又来了一条真实按键,旧草案一个字节都不落地。
#[test]
fn h0_generation_switch_during_scoring_rejects_the_stale_page() {
    let state = h0_state();
    let session = 9105;
    let client = h0_session(&state, session, "h0-entry-generation.exe");
    let _clock = H0Clock::at(Instant::now());
    h0_key(&state, &client, KeyMsg::Letter('n'));
    h0_key(&state, &client, KeyMsg::Letter('i'));

    let rejected_before = crate::sync_rerank::prepared_audit().rejected_session;
    let nested_page = Arc::new(Mutex::new(Vec::<String>::new()));
    let seam = H0Seam::scoring_and_recording({
        let state = Arc::clone(&state);
        let nested_page = Arc::clone(&nested_page);
        move |request: &ScoreRequest, cancel: &CancelToken| {
            assert!(!cancel.is_cancelled());
            // 评分期间新键到达:新代际的页经真实入口先落地,旧草案必须失效。
            let nested = dispatch(
                &state,
                Request::Key {
                    session,
                    key: KeyMsg::Backspace,
                },
            );
            assert!(!nested.candidates.is_empty(), "新键必须封出候选页");
            *nested_page.lock().unwrap() = nested.candidates.clone();
            h0_favor_second(request)
        }
    });
    let run = h0_seal(&state, &client);
    let reply = h0_sync(&state, &client);
    let runs = crate::sync_rerank::entry_runs();
    drop(seam);

    assert!(
        !run.installed && !run.enhanced,
        "旧代一个字节都不落地: {run:?}"
    );
    assert_eq!(runs.len(), 1, "只记录外层一条: {runs:?}");
    let record = &runs[0];
    assert_eq!(record.verdict, "rejected", "{record:?}");
    assert_eq!(
        record.rejection, "session",
        "旧代必须按会话维拒绝: {record:?}"
    );
    assert!(!record.installed && !record.enhanced, "{record:?}");
    assert!(record.scored, "{record:?}");
    assert!(record.published_identity_ok, "{record:?}");
    assert!(record.engine_live, "{record:?}");
    assert!(
        !record.engine_token_matches,
        "活页必须属于新代际,而不是旧令牌: {record:?}"
    );
    let nested = nested_page.lock().unwrap().clone();
    assert_eq!(record.engine_candidates, nested, "活页必须是新代际的页");
    assert!(!record.engine_enhanced, "旧草案不得把新代际的页改成增强页");
    assert_eq!(reply.candidates, nested, "回包必须投影当前活页");
    h0_assert_page(&state, &client, &reply);

    let audit = crate::sync_rerank::prepared_audit();
    assert!(
        audit.rejected_session > rejected_before,
        "旧代拒绝必须被如实计数: {audit:?}"
    );
    assert_eq!(audit.partial_writes, 0, "零部分写入: {audit:?}");
    assert_eq!(audit.late_enhanced, 0, "零迟到写入: {audit:?}");
    assert_eq!(audit.double_seal, 0, "{audit:?}");
    assert_eq!(audit.published_mismatch, 0, "{audit:?}");
    assert!(audit.is_clean(), "{audit:?}");
    let txn = state.transactions.audit();
    assert_eq!(txn.sealed_enhanced, 0, "外层草案绝不可写成增强: {txn:?}");
    assert!(txn.is_clean(), "{txn:?}");
}

/// 负控(跨会话/跨域):两条会话的页与代次互不串,私密切换只作废自己。
#[test]
fn h0_cross_session_and_private_switch_never_mix_pages() {
    let state = h0_state();
    let a = h0_session(&state, 9106, "h0-cross-a.exe");
    let b = h0_session(&state, 9107, "h0-cross-b.exe");
    let _clock = H0Clock::at(Instant::now());

    // 两条会话各自的输入帧:ni 与 hao,先由真实入口封出基础页。
    h0_key(&state, &a, KeyMsg::Letter('n'));
    h0_key(&state, &a, KeyMsg::Letter('i'));
    let a_base = a
        .handle
        .lock()
        .engine
        .current_page_identity()
        .expect("A 基础页");
    assert_eq!(a_base.actions[0].text, "你");
    h0_key(&state, &b, KeyMsg::Letter('h'));
    h0_key(&state, &b, KeyMsg::Letter('a'));
    h0_key(&state, &b, KeyMsg::Letter('o'));
    let b_base = b
        .handle
        .lock()
        .engine
        .current_page_identity()
        .expect("B 基础页");
    assert_eq!(b_base.actions[0].text, "好");

    // 第一阶段:两条会话各封一次,增强只落在自己的页上。
    let enhanced_before = state.transactions.audit().sealed_enhanced;
    let inputs = Arc::new(Mutex::new(Vec::<String>::new()));
    let calls = Arc::new(AtomicU64::new(0));
    let seam = H0Seam::scoring_and_recording({
        let calls = Arc::clone(&calls);
        let inputs = Arc::clone(&inputs);
        move |request: &ScoreRequest, cancel: &CancelToken| {
            assert!(!cancel.is_cancelled());
            calls.fetch_add(1, Ordering::Relaxed);
            inputs.lock().unwrap().push(request.input_raw.clone());
            h0_favor_second(request)
        }
    });
    let run_a = h0_seal(&state, &a);
    let reply_a = h0_sync(&state, &a);
    let run_b = h0_seal(&state, &b);
    let reply_b = h0_sync(&state, &b);
    let runs = crate::sync_rerank::entry_runs();
    assert!(run_a.enhanced && run_b.enhanced, "{run_a:?} {run_b:?}");
    assert_eq!(runs.len(), 2, "两条会话各一次封页: {runs:?}");
    assert_eq!(calls.load(Ordering::Relaxed), 2);
    assert_eq!(
        inputs.lock().unwrap().clone(),
        vec!["ni".to_string(), "hao".to_string()],
        "评分请求必须分别属于各自的会话帧"
    );
    assert_eq!(runs[0].session, a.session);
    assert_eq!(runs[1].session, b.session);
    assert_ne!(runs[0].instance, runs[1].instance);
    for record in &runs {
        assert_eq!(record.verdict, "enhanced", "{record:?}");
        assert!(record.installed && record.enhanced, "{record:?}");
        assert!(record.engine_live && record.engine_enhanced, "{record:?}");
        assert!(record.engine_token_matches, "{record:?}");
        assert!(record.published_identity_ok, "{record:?}");
    }
    assert_eq!(reply_a.candidates[0], "尼");
    assert_eq!(reply_b.candidates[0], "号");
    assert_eq!(runs[0].engine_candidates, reply_a.candidates);
    assert_eq!(runs[1].engine_candidates, reply_b.candidates);
    assert!(
        !reply_a
            .candidates
            .iter()
            .any(|text| text == "好" || text == "号"),
        "A 的页不得出现 B 的候选: {:?}",
        reply_a.candidates
    );
    assert!(
        !reply_b
            .candidates
            .iter()
            .any(|text| text == "你" || text == "尼"),
        "B 的页不得出现 A 的候选: {:?}",
        reply_b.candidates
    );
    h0_assert_page(&state, &a, &reply_a);
    h0_assert_page(&state, &b, &reply_b);
    assert_eq!(
        state.transactions.audit().sealed_enhanced,
        enhanced_before + 2,
        "两条会话各恰好一次增强"
    );
    // 先卸下评分器:第二阶段必须重新显式安装,不许沿用上一轮的装置。
    drop(seam);

    // 第二阶段:评分期间把 B 切到私密,只能作废 B 自己的页。
    let seam = H0Seam::scoring_and_recording({
        let state = Arc::clone(&state);
        move |request: &ScoreRequest, cancel: &CancelToken| {
            assert!(!cancel.is_cancelled());
            let reply = dispatch(&state, private_context(9107, 2));
            assert!(reply.candidates.is_empty(), "私密切换不得发布候选");
            h0_favor_second(request)
        }
    });
    let run = h0_seal(&state, &a);
    let reply = h0_sync(&state, &a);
    let runs = crate::sync_rerank::entry_runs();
    drop(seam);

    assert!(run.enhanced && run.installed, "{run:?}");
    assert_eq!(runs.len(), 1, "{runs:?}");
    let record = &runs[0];
    assert_eq!(record.session, a.session, "私密切换不得抢走 A 的封页");
    assert_eq!(record.verdict, "enhanced", "{record:?}");
    assert!(record.installed && record.enhanced, "{record:?}");
    assert!(
        record.engine_enhanced && record.engine_token_matches,
        "{record:?}"
    );
    assert_eq!(reply.candidates[0], "尼");
    assert_eq!(record.engine_candidates, reply.candidates);
    assert!(
        !reply
            .candidates
            .iter()
            .any(|text| text == "好" || text == "号"),
        "A 的页不得因 B 的私密切换而串域: {:?}",
        reply.candidates
    );
    h0_assert_page(&state, &a, &reply);
    assert!(
        state.live_published(9107).is_none(),
        "私密切换后 B 的旧页必须不可读"
    );
    let b_page_after = b_page(&b);
    assert_eq!(
        b_page_after.first().map(String::as_str),
        Some("号"),
        "B 的引擎页不得被 A 的评分或封页改写: {b_page_after:?}"
    );
    assert!(
        !b_page_after.iter().any(|text| text == "你" || text == "尼"),
        "B 的页不得串入 A 的候选: {b_page_after:?}"
    );
    assert_eq!(
        state.transactions.audit().sealed_enhanced,
        enhanced_before + 3,
        "跨会话竞态下仍然各一次: {:?}",
        state.transactions.audit()
    );
    let audit = crate::sync_rerank::prepared_audit();
    assert_eq!(audit.late_enhanced, 0, "{audit:?}");
    assert_eq!(audit.partial_writes, 0, "{audit:?}");
    assert!(audit.is_clean(), "{audit:?}");
}

/// 会话当下引擎页的候选文本(不做可见代过滤,只看引擎页本身)。
fn b_page(client: &WireSession) -> Vec<String> {
    client
        .handle
        .lock()
        .engine
        .current_page_identity()
        .map(|identity| {
            identity
                .actions
                .iter()
                .map(|action| action.text.clone())
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn h1_real_entry_defaults_to_predict() {
    use crate::sync_rerank::{EnhanceMode, TEST_MODE, install_test_worker};
    assert_eq!(EnhanceMode::parse(None), EnhanceMode::Predict);
    for raw in [Some("base"), Some(""), Some("STATIC"), Some("unknown")] {
        assert_eq!(EnhanceMode::parse(raw), EnhanceMode::Base);
    }
    for (session, raw, mode) in [
        (9201, "static", EnhanceMode::Static),
        (9202, "predict", EnhanceMode::Predict),
    ] {
        assert_eq!(EnhanceMode::parse(Some(raw)), mode);
        let mut state = h0_state();
        let worker = install_test_worker(Arc::get_mut(&mut state).unwrap());
        let client = h0_session(&state, session, "h1-entry.exe");
        let start = Instant::now();
        let _clock = H0Clock::at(start);
        let _deadline = H0Deadline::set(start + Duration::from_secs(1));
        TEST_MODE.set(Some(EnhanceMode::Base));
        h0_key(&state, &client, KeyMsg::Letter('n'));
        assert!(
            !client
                .handle
                .lock()
                .engine
                .current_page_identity()
                .unwrap()
                .enhanced
        );
        let worker = std::thread::spawn(worker);
        TEST_MODE.set(Some(mode));
        let reply = h0_key(&state, &client, KeyMsg::Letter('i'));
        TEST_MODE.set(None);
        let budget = worker.join().unwrap();
        assert_eq!((budget.max_candidates, budget.max_trie_nodes), (32, 512));
        assert!(
            client
                .handle
                .lock()
                .engine
                .current_page_identity()
                .unwrap()
                .enhanced
        );
        h0_assert_page(&state, &client, &reply);
    }
}

#[test]
fn fast_tree_seals_once_without_ar_without_a_tier_or_after_timeout() {
    use crate::sync_rerank::{EnhanceMode, TEST_MODE, install_test_worker};
    use lueying_ranking::{
        DecisionTree, FastRanker, MAX_FEATURES, RankFusion, TreeEnsemble, TreeNode,
    };
    for (session, worker, us, mode, enhanced) in [
        (9210, false, 12000, EnhanceMode::Predict, true),
        (9211, true, 2500, EnhanceMode::Predict, true),
        (9212, false, 12000, EnhanceMode::Base, false),
        (9213, false, 0, EnhanceMode::Predict, false),
        (9214, true, 12000, EnhanceMode::Predict, true),
    ] {
        let mut state = h0_state();
        let init = Arc::get_mut(&mut state).unwrap();
        let tree = TreeEnsemble::from_trees_residual(
            vec![DecisionTree::new(vec![TreeNode::leaf(0.5)])],
            1,
            MAX_FEATURES as u16,
        )
        .unwrap();
        init.rank_fusion = Arc::new(RankFusion::with_fast_ranker(
            FastRanker::with_model(tree).unwrap(),
        ));
        let _idle = worker.then(|| install_test_worker(init));
        let client = h0_session(&state, session, "fast-entry.exe");
        let start = Instant::now();
        let _clock = H0Clock::at(start);
        let _deadline = H0Deadline::set(start + Duration::from_micros(us));
        TEST_MODE.set(Some(mode));
        let reply = h0_key(&state, &client, KeyMsg::Letter('n'));
        TEST_MODE.set(None);
        h0_assert_page(&state, &client, &reply);
        assert_eq!(
            state.rerank_sync_metrics.snapshot().timeouts,
            u64::from(worker && us == 12000)
        );
        let audit = state.transactions.audit();
        assert_eq!(audit.sealed_enhanced, u64::from(enhanced));
        assert_eq!(audit.sealed_base + audit.sealed_enhanced, 1);
        assert!(audit.is_clean());
    }
}
