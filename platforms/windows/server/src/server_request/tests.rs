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
