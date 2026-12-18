//! v3 / v4 / v5 线上格式、兼容转换与混装隔离。
//!
//! v3/v4 的字节布局是发布契约:这里既有编解码往返,也有发布时的字节快照。
//! 新版本只能新增自己的管道与结构,不能改旧结构里的字段顺序。

use super::v3::{V3Reply, V3Request};
use super::v4::{V4ContextPayload, V4Reply, V4Request};
use super::*;

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn body<T: Serialize>(value: &T) -> Vec<u8> {
    let frame = encode(value).expect("encode");
    frame[4..].to_vec()
}

#[test]
fn v5_context_round_trips_both_sides_anchors_and_private_state() {
    let request = Request::Context {
        session: 7,
        payload: ContextPayload {
            left: ContextText::Known("我喜欢".into()),
            right: ContextText::Known("的天气".into()),
            privacy: WirePrivacyState::Private,
            hwnd: 0x1234,
            epoch: 9,
            sequence: 10,
            anchor_revision: 11,
            fallback_left: false,
            fallback_right: true,
            selection_non_empty: true,
        },
    };
    let frame = encode(&request).expect("encode");
    let decoded: Request = decode(&frame[4..]).expect("decode");
    match decoded {
        Request::Context { session, payload } => {
            assert_eq!(session, 7);
            assert_eq!(payload.left, ContextText::Known("我喜欢".into()));
            assert_eq!(payload.right, ContextText::Known("的天气".into()));
            assert_eq!(payload.privacy, WirePrivacyState::Private);
            assert_eq!(payload.anchor_revision, 11);
            assert!(payload.fallback_right);
            assert!(payload.selection_non_empty);
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn v5_unknown_privacy_is_not_collapsed_to_normal() {
    let request = Request::Context {
        session: 1,
        payload: ContextPayload {
            privacy: WirePrivacyState::Unknown,
            ..ContextPayload::default()
        },
    };
    let decoded: Request = decode(&body(&request)).expect("decode");
    let Request::Context { payload, .. } = decoded else {
        panic!("必须是 Context");
    };
    assert_eq!(payload.privacy, WirePrivacyState::Unknown);
    assert!(payload.is_private(), "未知范围按受限处理");
}

#[test]
fn v3_context_decodes_and_becomes_left_only_normal_privacy() {
    let old = V3Request::Context {
        session: 7,
        text: "计算结果如下".into(),
        private: false,
        fallback: true,
        hwnd: 0x55,
        epoch: 3,
    };
    let frame = encode(&old).expect("encode v3");
    let decoded: V3Request = decode(&frame[4..]).expect("decode v3");
    let Request::Context { session, payload } = decoded.into_current() else {
        panic!("v3 Context 必须转换成当前 Context");
    };
    assert_eq!(session, 7);
    assert_eq!(payload.left, ContextText::Known("计算结果如下".into()));
    assert_eq!(payload.right, ContextText::Unknown);
    assert_eq!(payload.privacy, WirePrivacyState::Normal);
    assert_eq!(payload.epoch, 3);
    assert!(payload.fallback_left);
    assert!(!payload.fallback_right);
}

#[test]
fn v3_private_context_maps_to_private_not_unknown() {
    let Request::Context { payload, .. } = V3Request::Context {
        session: 1,
        text: String::new(),
        private: true,
        fallback: false,
        hwnd: 0,
        epoch: 0,
    }
    .into_current() else {
        panic!("必须是 Context");
    };
    assert_eq!(payload.privacy, WirePrivacyState::Private);
}

#[test]
fn a_context_payload_without_selection_evidence_decodes_losslessly() {
    // 升级前写入/发出的 v5 负载没有 `selection_non_empty`。旧负载必须逐字段
    // 无损解码,选区证据按保守的 `false` 补齐,绝不能因此丢掉左右文。
    let old = serde_json::json!({
        "left": {"Known": "我喜欢"},
        "right": {"Known": "的天气"},
        "privacy": 162,
        "hwnd": 4660,
        "epoch": 9,
        "sequence": 10,
        "anchor_revision": 11,
        "fallback_left": false,
        "fallback_right": true,
    });
    let payload: ContextPayload = serde_json::from_value(old).expect("old v5 payload");
    assert_eq!(payload.left, ContextText::Known("我喜欢".into()));
    assert_eq!(payload.right, ContextText::Known("的天气".into()));
    assert_eq!(payload.privacy, WirePrivacyState::Normal);
    assert_eq!(payload.hwnd, 4660);
    assert_eq!(payload.epoch, 9);
    assert_eq!(payload.sequence, 10);
    assert_eq!(payload.anchor_revision, 11);
    assert!(!payload.fallback_left);
    assert!(payload.fallback_right);
    assert!(!payload.selection_non_empty, "旧负载没有选区证据");
    // 整帧走同一路径,请求身份也不丢。
    let request = serde_json::json!({
        "Context": {
            "session": 7,
            "payload": {
                "left": {"Known": "结果"},
                "right": "Unknown",
                "privacy": 161,
                "hwnd": 0,
                "epoch": 1,
                "sequence": 2,
                "anchor_revision": 3,
                "fallback_left": true,
                "fallback_right": false,
            },
        },
    });
    let decoded: Request = serde_json::from_value(request).expect("old v5 request");
    let Request::Context { session, payload } = decoded else {
        panic!("必须是 Context");
    };
    assert_eq!(session, 7);
    assert_eq!(payload.left, ContextText::Known("结果".into()));
    assert_eq!(payload.right, ContextText::Unknown);
    assert!(payload.fallback_left);
    assert!(!payload.selection_non_empty);
    // 新负载照常往返:只多带一个布尔位。
    let new = Request::Context {
        session: 1,
        payload: ContextPayload {
            selection_non_empty: true,
            ..ContextPayload::default()
        },
    };
    let decoded: Request = decode(&body(&new)).expect("decode v5");
    let Request::Context { payload, .. } = decoded else {
        panic!("必须是 Context");
    };
    assert!(payload.selection_non_empty);
}

#[test]
fn v4_context_decodes_and_maps_the_legacy_boolean() {
    for (private, expected) in [
        (false, WirePrivacyState::Normal),
        (true, WirePrivacyState::Private),
    ] {
        let old = V4Request::Context {
            session: 8,
            payload: V4ContextPayload {
                left: ContextText::Known("左".into()),
                right: ContextText::Known("右".into()),
                private,
                hwnd: 0x99,
                epoch: 4,
                sequence: 5,
                anchor_revision: 6,
                fallback_left: true,
                fallback_right: false,
            },
        };
        let decoded: V4Request = decode(&body(&old)).expect("decode v4");
        let Request::Context { session, payload } = decoded.into() else {
            panic!("v4 Context 必须转换成当前 Context");
        };
        assert_eq!(session, 8);
        assert_eq!(payload.privacy, expected);
        assert_eq!(payload.left, ContextText::Known("左".into()));
        assert_eq!(payload.right, ContextText::Known("右".into()));
        assert_eq!(payload.anchor_revision, 6);
    }
}

#[test]
fn v4_request_bytes_are_frozen() {
    let request = V4Request::Context {
        session: 7,
        payload: V4ContextPayload {
            left: ContextText::Known("我喜欢".into()),
            right: ContextText::Known("天气".into()),
            private: true,
            hwnd: 0x1234_5678,
            epoch: 9,
            sequence: 10,
            anchor_revision: 11,
            fallback_left: true,
            fallback_right: false,
        },
    };
    assert_eq!(
        hex(&body(&request)),
        "03070109e68891e5969ce6aca20106e5a4a9e6b09401f8acd19101090a0b0100"
    );
}

#[test]
fn v4_reply_bytes_are_frozen() {
    let reply = V4Reply {
        commits: vec!["你".into(), "好".into()],
        preedit: "ni".into(),
        chinese: true,
        fullwidth: true,
        passthrough: false,
        groups: vec![("a".into(), 1)],
        user: "u".into(),
        user_entries: 2,
        status: None,
        candidates: vec!["你".into(), "尼".into()],
        page: 1,
        page_size: 9,
        highlight: 1,
        publication_revision: 42,
        ext: None,
    };
    assert_eq!(
        hex(&body(&reply)),
        "0203e4bda003e5a5bd026e6901010001016101017502000203e4bda003e5b0bc0109012a00"
    );
}

#[test]
fn v3_request_and_reply_bytes_are_frozen() {
    let request = V3Request::Context {
        session: 7,
        text: "我喜欢".into(),
        private: false,
        fallback: true,
        hwnd: 0x55,
        epoch: 3,
    };
    assert_eq!(hex(&body(&request)), "030709e68891e5969ce6aca200015503");

    let reply = V3Reply {
        commits: vec!["你".into()],
        preedit: "ni".into(),
        chinese: true,
        candidates: vec!["你".into(), "尼".into()],
        page: 0,
        page_size: 9,
        highlight: 1,
        ..V3Reply::default()
    };
    assert_eq!(
        hex(&body(&reply)),
        "0103e4bda0026e69010000000000000203e4bda003e5b0bc00090100"
    );
}

#[test]
fn v3_reply_stays_decodable_without_new_fields() {
    let old = V3Reply {
        commits: vec!["你".into()],
        preedit: "ni".into(),
        chinese: true,
        candidates: vec!["你".into(), "尼".into()],
        page: 0,
        page_size: 9,
        highlight: 1,
        ..V3Reply::default()
    };
    let frame = encode(&old).expect("encode old reply");
    let decoded: V3Reply = decode(&frame[4..]).expect("old DLL decodes v3 reply");
    assert_eq!(decoded.commits, ["你"]);
    let v5: Reply = decoded.into();
    assert_eq!(v5.candidates, ["你", "尼"]);
    assert_eq!(v5.publication_revision, 0);
    assert!(v5.commit_parts.is_empty(), "v3 没有逐片段元数据");
}

#[test]
fn v4_reply_round_trips_and_drops_new_metadata() {
    let reply = Reply {
        commits: vec!["你".into()],
        commit_parts: vec![CommitPart::new(
            WireCommitId {
                instance: 3,
                counter: 4,
            },
            "你",
            0,
        )],
        preedit: "ni".into(),
        chinese: true,
        publication_revision: 42,
        ..Reply::default()
    };
    let old = V4Reply::from(reply.clone());
    let encoded = encode(&old).expect("encode v4 reply");
    let decoded: V4Reply = decode(&encoded[4..]).expect("decode v4 reply");
    let back: Reply = decoded.into();
    assert_eq!(back.commits, ["你"]);
    assert_eq!(back.publication_revision, 42);
    assert!(back.commit_parts.is_empty(), "v4 不发逐片段元数据");
}

#[test]
fn v5_reply_keeps_commit_parts_and_concat_helpers() {
    let parts = vec![
        CommitPart::new(
            WireCommitId {
                instance: 9,
                counter: 1,
            },
            "你好",
            0,
        ),
        CommitPart::new(
            WireCommitId {
                instance: 9,
                counter: 2,
            },
            "世界",
            1,
        ),
    ];
    let reply = Reply {
        commits: vec!["你好".into(), "世界".into()],
        commit_parts: parts.clone(),
        ..Reply::default()
    };
    let decoded: Reply = decode(&body(&reply)).expect("decode v5 reply");
    assert_eq!(decoded.commit_parts, parts);
    assert_eq!(decoded.concat_commits(), "你好世界");
    for (part, text) in decoded.commit_parts.iter().zip(&decoded.commits) {
        assert_eq!(part.text, *text);
        assert_eq!(part.utf16_len, text.encode_utf16().count() as u32);
    }
}

#[test]
fn align_commit_parts_fills_missing_segments_without_moving_existing_ids() {
    let mut reply = Reply {
        commits: vec!["甲".into(), "乙".into(), "丙".into()],
        commit_parts: vec![CommitPart::new(
            WireCommitId {
                instance: 5,
                counter: 1,
            },
            "甲",
            7,
        )],
        ..Reply::default()
    };
    reply.align_commit_parts();
    assert_eq!(reply.commit_parts.len(), 3);
    assert_eq!(reply.commit_parts[0].commit_id.instance, 5);
    assert_eq!(reply.commit_parts[0].commit_id.counter, 1);
    assert_eq!(reply.commit_parts[0].ordinal, 7, "既有 ordinal 不能被重排");
    assert_eq!(reply.commit_parts[1].text, "乙");
    assert_eq!(reply.commit_parts[1].commit_id, WireCommitId::UNASSIGNED);
    assert_eq!(reply.commit_parts[1].ordinal, 8);
    assert_eq!(reply.commit_parts[2].ordinal, 9);
}

#[test]
fn commit_ack_round_trips_without_any_text() {
    let batch = CommitAckBatch {
        session: 3,
        incarnation: 11,
        focus_epoch: 7,
        batch_id: 99,
        outcomes: vec![
            (
                WireCommitId {
                    instance: 1,
                    counter: 2,
                },
                WireWriteProof::Applied,
            ),
            (
                WireCommitId {
                    instance: 1,
                    counter: 3,
                },
                WireWriteProof::EndCompositionFailed,
            ),
            (
                WireCommitId {
                    instance: 1,
                    counter: 4,
                },
                WireWriteProof::Ambiguous,
            ),
        ],
    };
    let request = Request::CommitAck(batch.clone());
    let encoded = body(&request);
    let decoded: Request = decode(&encoded).expect("decode v5 ack");
    let Request::CommitAck(back) = decoded else {
        panic!("必须是 CommitAck");
    };
    assert_eq!(back, batch);
    // ACK 结构里没有文本字段:编码结果不会出现任何候选/拼音正文。
    let as_text = String::from_utf8_lossy(&encoded);
    assert!(!as_text.contains("秘密"));
    assert_eq!(request.kind(), "CommitAck");
}

#[test]
fn pipe_names_are_version_isolated() {
    assert_eq!(PROTOCOL_VERSION, 5);
    assert_eq!(V4_PROTOCOL_VERSION, 4);
    assert_eq!(LEGACY_PROTOCOL_VERSION, 3);
    assert_ne!(PIPE_NAME, PIPE_NAME_V4);
    assert_ne!(PIPE_NAME, PIPE_NAME_V3);
    assert_ne!(PIPE_NAME_V4, PIPE_NAME_V3);
    assert_eq!(pipe_name_for_suffix("abc"), format!("{PIPE_NAME}.tabc"));
    assert_eq!(
        pipe_name_v4_for_suffix("abc"),
        format!("{PIPE_NAME_V4}.tabc")
    );
    assert_eq!(
        pipe_name_v3_for_suffix("abc"),
        format!("{PIPE_NAME_V3}.tabc")
    );
}

#[test]
fn a_v5_context_frame_is_not_mistaken_for_v3_or_v4() {
    let new = Request::Context {
        session: 1,
        payload: ContextPayload {
            left: ContextText::Known("左".into()),
            right: ContextText::Known("右".into()),
            privacy: WirePrivacyState::Private,
            ..ContextPayload::default()
        },
    };
    let body = body(&new);
    // 版本隔离:新旧结构不共享解码路径,不能把 v5 体当成旧请求。
    assert!(decode::<V3Request>(&body).is_err(), "v5 报文不能喂给 v3");
    assert!(decode::<V4Request>(&body).is_err(), "v5 报文不能喂给 v4");
}

#[test]
fn a_v4_context_frame_is_not_mistaken_for_v3_or_v5() {
    let old = V4Request::Context {
        session: 1,
        payload: V4ContextPayload {
            left: ContextText::Known("左".into()),
            right: ContextText::Known("右".into()),
            ..V4ContextPayload::default()
        },
    };
    let body = body(&old);
    assert!(decode::<V3Request>(&body).is_err(), "v4 报文不能喂给 v3");
    assert!(decode::<Request>(&body).is_err(), "v4 报文不能喂给 v5");
}

#[test]
fn a_v5_commit_ack_frame_is_never_decoded_as_an_old_request() {
    let ack = Request::CommitAck(CommitAckBatch {
        session: 1,
        incarnation: 2,
        focus_epoch: 3,
        batch_id: 4,
        outcomes: vec![(
            WireCommitId {
                instance: 5,
                counter: 6,
            },
            WireWriteProof::Applied,
        )],
    });
    let body = body(&ack);
    assert!(decode::<V3Request>(&body).is_err(), "v5 ACK 不能喂给 v3");
    assert!(decode::<V4Request>(&body).is_err(), "v5 ACK 不能喂给 v4");
}

#[test]
fn mixed_v3_v4_v5_requests_share_one_unified_pipeline() {
    let v3 = V3Request::Key {
        session: 1,
        key: KeyMsg::Letter('n'),
    };
    let v4 = V4Request::Key {
        session: 2,
        key: KeyMsg::Letter('i'),
    };
    let v5 = Request::Key {
        session: 3,
        key: KeyMsg::Letter('h'),
    };

    let from_v3: Request = decode::<V3Request>(&body(&v3)).unwrap().into_current();
    let from_v4: Request = decode::<V4Request>(&body(&v4)).unwrap().into();
    let from_v5: Request = decode::<Request>(&body(&v5)).unwrap();
    let sessions = [from_v3, from_v4, from_v5].map(|request| match request {
        Request::Key { session, .. } => session,
        other => panic!("{other:?}"),
    });
    assert_eq!(sessions, [1, 2, 3], "三版请求进入同一处理路径");
}

#[test]
fn mixed_replies_use_each_versions_own_shape() {
    let reply = Reply {
        commits: vec!["你好".into()],
        commit_parts: vec![CommitPart::new(
            WireCommitId {
                instance: 8,
                counter: 1,
            },
            "你好",
            0,
        )],
        preedit: "ni".into(),
        chinese: true,
        candidates: vec!["你好".into()],
        page_size: 9,
        ..Reply::default()
    };

    let v5_bytes = body(&reply);
    let v4_bytes = body(&V4Reply::from(reply.clone()));
    let v3_bytes = body(&V3Reply::from(reply));

    let v5: Reply = decode(&v5_bytes).expect("v5");
    let v4: Reply = decode::<V4Reply>(&v4_bytes).expect("v4").into();
    let v3: Reply = decode::<V3Reply>(&v3_bytes).expect("v3").into();
    for back in [&v5, &v4, &v3] {
        assert_eq!(back.commits, ["你好"]);
        assert_eq!(back.preedit, "ni");
    }
    assert_eq!(v5.commit_parts.len(), 1);
    assert!(v4.commit_parts.is_empty());
    assert!(v3.commit_parts.is_empty());
}

#[test]
fn downgrading_to_v4_fails_closed_and_drops_ack() {
    let normal = Request::Context {
        session: 1,
        payload: ContextPayload {
            privacy: WirePrivacyState::Normal,
            ..ContextPayload::default()
        },
    };
    let V4Request::Context { payload, .. } = normal.downgrade_to_v4().expect("v4") else {
        panic!("必须是 Context");
    };
    assert!(!payload.private);

    for privacy in [WirePrivacyState::Private, WirePrivacyState::Unknown] {
        let request = Request::Context {
            session: 1,
            payload: ContextPayload {
                privacy,
                ..ContextPayload::default()
            },
        };
        let V4Request::Context { payload, .. } = request.downgrade_to_v4().expect("v4") else {
            panic!("必须是 Context");
        };
        assert!(payload.private, "{privacy:?} 在 v4 只能按受限上报");
    }

    let ack = Request::CommitAck(CommitAckBatch::default());
    assert!(ack.downgrade_to_v4().is_none(), "v4 没有 ACK 语义");
}

#[test]
fn downgrading_to_v3_fails_closed_and_drops_ack() {
    let normal = Request::Context {
        session: 1,
        payload: ContextPayload {
            left: ContextText::Known("左".into()),
            right: ContextText::Known("右".into()),
            privacy: WirePrivacyState::Normal,
            hwnd: 9,
            epoch: 3,
            fallback_left: true,
            ..ContextPayload::default()
        },
    };
    let V3Request::Context {
        text,
        private,
        fallback,
        hwnd,
        epoch,
        ..
    } = normal.downgrade_to_v3().expect("v3")
    else {
        panic!("必须是 Context");
    };
    assert_eq!(text, "左", "v3 只保留左邻正文");
    assert!(!private);
    assert!(fallback);
    assert_eq!((hwnd, epoch), (9, 3));

    for privacy in [WirePrivacyState::Private, WirePrivacyState::Unknown] {
        let request = Request::Context {
            session: 1,
            payload: ContextPayload {
                privacy,
                ..ContextPayload::default()
            },
        };
        let V3Request::Context { private, .. } = request.downgrade_to_v3().expect("v3") else {
            panic!("必须是 Context");
        };
        assert!(private, "{privacy:?} 在 v3 只能按受限上报");
    }

    let ack = Request::CommitAck(CommitAckBatch::default());
    assert!(ack.downgrade_to_v3().is_none(), "v3 没有 ACK 语义");
}

#[test]
fn legacy_wire_tickets_never_keep_personal_or_manage_bits() {
    let all = CapabilitySet::SERVER_INTERNAL;
    for version in [3, 4] {
        let ticket = ConnectionTicket::issued_for_wire(version, 7, 11, all);
        assert!(ticket.allows(CapabilitySet::BASIC_INPUT));
        assert!(!ticket.allows(CapabilitySet::PERSONAL_READ), "v{version}");
        assert!(!ticket.allows(CapabilitySet::PERSONAL_WRITE), "v{version}");
        assert!(!ticket.allows(CapabilitySet::MANAGE), "v{version}");
        // 即使请求方声称需要个人写入,旧票据也不能放行。
        let live = ticket
            .next_request()
            .with_action_version(1)
            .with_capabilities(ticket.capability_mask);
        assert_eq!(
            ticket.validate(&live, CapabilitySet::PERSONAL_WRITE),
            Err(TicketRejection::CapabilityMissing)
        );
    }

    // 当前版本也不会因版本协商自动拿到管理位:只传协商结果时没有管理位。
    let negotiated = version::negotiated_capabilities(PROTOCOL_VERSION);
    let current = ConnectionTicket::issued_for_wire(PROTOCOL_VERSION, 7, 11, negotiated);
    assert!(current.allows(CapabilitySet::PERSONAL_READ));
    assert!(current.allows(CapabilitySet::PERSONAL_WRITE));
    assert!(!current.allows(CapabilitySet::MANAGE));

    // 管理位只能由服务端在身份/映像校验之后显式授予;票据按版本保留它,
    // 但旧协议版本仍会把它裁掉。
    let explicitly_managed = ConnectionTicket::issued_for_wire(PROTOCOL_VERSION, 7, 11, all);
    assert!(explicitly_managed.allows(CapabilitySet::MANAGE));
    let legacy_managed = ConnectionTicket::issued_for_wire(4, 7, 11, all);
    assert!(!legacy_managed.allows(CapabilitySet::MANAGE));

    let managed = ConnectionTicket::issue(7, 11, CapabilitySet::MANAGE);
    assert!(managed.allows(CapabilitySet::MANAGE));
    assert!(!managed.allows(CapabilitySet::BASIC_INPUT));
}

#[test]
fn ticket_validation_rejects_replay_cross_instance_privacy_and_escalation() {
    let issued = ConnectionTicket::issue(
        42,
        9001,
        CapabilitySet::BASIC_INPUT
            .union(CapabilitySet::PERSONAL_READ)
            .union(CapabilitySet::PERSONAL_WRITE),
    );
    let live = issued.next_request().with_action_version(10);
    assert_eq!(
        issued.validate(&live, CapabilitySet::PERSONAL_WRITE),
        Ok(())
    );

    // 重放同一条请求序号。
    let replay = live.next_request().with_action_version(10);
    // replay 本身是 live 的合法后继,说明校验只看相邻序号;
    // 再把旧票据当成当前票据,就会因序号不连续被拒。
    assert_eq!(
        issued.validate(&replay, CapabilitySet::BASIC_INPUT),
        Err(TicketRejection::RequestSequence)
    );
    // 同一张票据被重复提交(序号没有前进)。
    assert_eq!(
        live.validate(&live, CapabilitySet::BASIC_INPUT),
        Err(TicketRejection::RequestSequence)
    );

    // 跨实例:重连换新代次,旧票据立即失效。
    let other_instance = ConnectionTicket {
        instance_gen: 9002,
        ..live
    };
    assert_eq!(
        issued.validate(&other_instance, CapabilitySet::BASIC_INPUT),
        Err(TicketRejection::InstanceMismatch)
    );

    // 跨会话。
    let other_session = ConnectionTicket {
        session_id: 43,
        ..live
    };
    assert_eq!(
        issued.validate(&other_session, CapabilitySet::BASIC_INPUT),
        Err(TicketRejection::SessionMismatch)
    );

    // 动作版本回退(相对已经受理的版本,而不是签发时的 0)。
    let advanced = issued.next_request().with_action_version(10);
    let stale_action = ConnectionTicket {
        action_version: 9,
        ..advanced.next_request()
    };
    assert_eq!(
        advanced.validate(&stale_action, CapabilitySet::BASIC_INPUT),
        Err(TicketRejection::ActionVersionStale)
    );

    // 隐私代次回退(相对已经受理的代次)。
    let private = advanced
        .next_request()
        .with_action_version(11)
        .with_privacy_generation(2);
    assert_eq!(
        advanced.validate(&private, CapabilitySet::BASIC_INPUT),
        Ok(())
    );
    let stale_privacy = ConnectionTicket {
        privacy_gen: 1,
        ..private.next_request().with_action_version(12)
    };
    assert_eq!(
        private.validate(&stale_privacy, CapabilitySet::BASIC_INPUT),
        Err(TicketRejection::PrivacyGenerationStale)
    );

    // 实时能力位放大:旧票据只发了基础输入,新求值却冒出个人写入。
    let basic_ticket = ConnectionTicket::issue(42, 9001, CapabilitySet::BASIC_INPUT);
    let escalated = basic_ticket
        .next_request()
        .with_capabilities(CapabilitySet::BASIC_INPUT.union(CapabilitySet::PERSONAL_WRITE));
    assert_eq!(
        basic_ticket.validate(&escalated, CapabilitySet::BASIC_INPUT),
        Err(TicketRejection::CapabilityEscalation)
    );

    // 未签发票据(会话号/实例代次为 0)不能当合法起点。
    let unissued = ConnectionTicket::default();
    assert_eq!(
        unissued.validate(&live, CapabilitySet::BASIC_INPUT),
        Err(TicketRejection::Unissued)
    );
    assert_eq!(
        issued.validate(&ConnectionTicket::default(), CapabilitySet::BASIC_INPUT),
        Err(TicketRejection::Unissued)
    );
}

#[test]
fn ticket_fields_round_trip_without_any_text() {
    let ticket = ConnectionTicket::issue(
        7,
        11,
        CapabilitySet::BASIC_INPUT.union(CapabilitySet::PERSONAL_READ),
    )
    .next_request()
    .with_page(3)
    .with_action_version(19)
    .with_privacy_generation(2);
    let text = serde_json::to_string(&ticket).expect("encode");
    assert!(!text.contains("候选"));
    let back: ConnectionTicket = serde_json::from_str(&text).expect("decode");
    assert_eq!(back, ticket);
    assert!(back.allows(CapabilitySet::BASIC_INPUT));
    assert!(!back.allows(CapabilitySet::PERSONAL_WRITE));

    // 能力集本身也只序列化位,不带任何正文。
    let frame = body(&ticket);
    let decoded: ConnectionTicket = decode(&frame).expect("postcard");
    assert_eq!(decoded, ticket);
}

#[test]
fn request_capability_requirements_keep_host_and_personal_paths_apart() {
    let basic = [
        Request::Key {
            session: 1,
            key: KeyMsg::Letter('n'),
        },
        Request::Sync { session: 1 },
        Request::Context {
            session: 1,
            payload: ContextPayload {
                privacy: WirePrivacyState::Normal,
                ..ContextPayload::default()
            },
        },
        Request::Hello {
            session: 1,
            host: "host.exe".into(),
        },
    ];
    for request in &basic {
        assert!(
            request
                .required_capabilities()
                .contains(CapabilitySet::BASIC_INPUT),
            "{:?}",
            request.kind()
        );
        assert!(
            !request
                .required_capabilities()
                .contains(CapabilitySet::PERSONAL_READ),
            "{:?} 不得硬要求个人读",
            request.kind()
        );
        assert!(
            !request
                .required_capabilities()
                .contains(CapabilitySet::PERSONAL_WRITE),
            "{:?} 不得硬要求个人写",
            request.kind()
        );
    }

    let ack = Request::CommitAck(CommitAckBatch::default());
    assert!(
        ack.required_capabilities()
            .contains(CapabilitySet::PERSONAL_WRITE),
        "写回证明是学习入口,必须先有个人写能力"
    );
    assert!(!ack.required_capabilities().contains(CapabilitySet::MANAGE));

    let export = Request::ExportUser;
    assert!(
        export
            .required_capabilities()
            .contains(CapabilitySet::MANAGE)
    );
    assert!(
        export
            .required_capabilities()
            .contains(CapabilitySet::PERSONAL_READ)
    );
    let import = Request::ImportUser {
        text: String::new(),
    };
    assert!(
        import
            .required_capabilities()
            .contains(CapabilitySet::MANAGE)
    );
    assert!(
        import
            .required_capabilities()
            .contains(CapabilitySet::PERSONAL_WRITE)
    );

    // 会话号只从真正绑定会话的请求里取。
    assert_eq!(ack.session_id(), Some(0));
    assert_eq!(export.session_id(), None);
    assert_eq!(import.session_id(), None);
}

// ---------------------------------------------------------------------------
// v6 独立线协议:R15P 新增面。旧 v3/v4/v5 的结构与黄金字节保持不变。
// ---------------------------------------------------------------------------

fn v6_key(session: u64, key: char) -> Request {
    Request::Key {
        session,
        key: KeyMsg::Letter(key),
    }
}

fn v6_ticket(seq: u64) -> V6Ticket {
    let ticket = V6Ticket::issue(
        7,
        11,
        13,
        CapabilitySet::BASIC_INPUT
            .union(CapabilitySet::PERSONAL_READ)
            .union(CapabilitySet::PERSONAL_WRITE)
            .union(CapabilitySet::MANAGE),
    );
    V6Ticket {
        request_seq: seq,
        ..ticket
    }
}

fn v6_accept(server: &mut V6Server, session: u64) -> V6Ticket {
    let reply = server.accept(
        V6_PROTOCOL_VERSION,
        session,
        "host.exe",
        CapabilitySet::SERVER_INTERNAL,
    );
    assert_eq!(reply.status, V6Status::Accepted);
    assert_eq!(reply.effective_status(), V6Status::Accepted);
    reply.ticket.expect("v6 Hello 必须签发服务端票")
}

#[test]
fn v6_request_shell_round_trips_all_four_variants() {
    let ticket = v6_ticket(3);
    let requests = [
        V6Request::hello(7, "host.exe", CapabilitySet::SERVER_INTERNAL),
        V6Request::dispatch(ticket, 4, V6Intent::Input, v6_key(ticket.session_id, 'n')),
        V6Request::host_ack(
            ticket,
            4,
            ticket,
            V6HostAckBatch {
                batch_id: 19,
                proofs: vec![V6CommitProof {
                    commit_id: WireCommitId {
                        instance: 13,
                        counter: 2,
                    },
                    ordinal: 0,
                    utf16_len: 1,
                    proof: WireWriteProof::Applied,
                }],
            },
        ),
        V6Request::query_outcome(ticket.connection_id, ticket.instance_gen, 3),
    ];
    for request in requests {
        let frame = encode(&request).expect("v6 编码");
        let decoded: V6Request = decode(&frame[4..]).expect("v6 解码");
        assert_eq!(decoded.kind(), request.kind());
        match (&request, &decoded) {
            (
                V6Request::Hello {
                    session,
                    host,
                    requested,
                },
                V6Request::Hello {
                    session: got_session,
                    host: got_host,
                    requested: got_requested,
                },
            ) => {
                assert_eq!(session, got_session);
                assert_eq!(host, got_host);
                assert_eq!(requested, got_requested);
            }
            (
                V6Request::Dispatch {
                    previous,
                    next_seq,
                    intent,
                    ..
                },
                V6Request::Dispatch {
                    previous: got_previous,
                    next_seq: got_seq,
                    intent: got_intent,
                    body,
                },
            ) => {
                assert_eq!(previous, got_previous);
                assert_eq!(next_seq, got_seq);
                assert_eq!(intent, got_intent);
                assert!(matches!(
                    body,
                    Request::Key {
                        key: KeyMsg::Letter('n'),
                        ..
                    }
                ));
            }
            (
                V6Request::HostAck {
                    previous,
                    next_seq,
                    issued,
                    batch,
                },
                V6Request::HostAck {
                    previous: got_previous,
                    next_seq: got_seq,
                    issued: got_issued,
                    batch: got_batch,
                },
            ) => {
                assert_eq!(previous, got_previous);
                assert_eq!(next_seq, got_seq);
                assert_eq!(issued, got_issued);
                assert_eq!(batch, got_batch);
            }
            (
                V6Request::QueryOutcome {
                    original_connection,
                    instance,
                    seq,
                },
                V6Request::QueryOutcome {
                    original_connection: got_connection,
                    instance: got_instance,
                    seq: got_seq,
                },
            ) => {
                assert_eq!(original_connection, got_connection);
                assert_eq!(instance, got_instance);
                assert_eq!(seq, got_seq);
            }
            _ => panic!("v6 外壳变体不能串位"),
        }
    }
}

#[test]
fn v6_reply_round_trips_ticket_reply_and_ordered_actions() {
    let ticket = v6_ticket(5);
    let action = ActionId::from_source(
        0,
        V6ActionKind::Pick,
        b"ab\xe4\xbd\xa0",
        2,
        5,
        V6ConsumeUnit::Utf16,
        1,
        "你",
    )
    .expect("action");
    let reply = V6Reply::accepted(
        6,
        ticket,
        Reply {
            commits: vec!["你".into()],
            preedit: "ni".into(),
            candidates: vec!["你".into()],
            ..Reply::default()
        },
        vec![action.clone()],
    );
    let frame = encode(&reply).expect("v6 reply encode");
    let decoded: V6Reply = decode(&frame[4..]).expect("v6 reply decode");
    assert_eq!(decoded.seq, 6);
    assert_eq!(decoded.status, V6Status::Accepted);
    assert_eq!(decoded.ticket, Some(ticket));
    assert_eq!(decoded.actions, vec![action]);
    assert_eq!(decoded.effective_status(), V6Status::Accepted);
    assert!(decoded.metadata_complete());
    assert_eq!(decoded.reply.expect("原 Reply").preedit, "ni");
}

#[test]
fn v6_missing_metadata_never_defaults_to_accepted() {
    let ticket = v6_ticket(1);
    let mut reply = V6Reply::accepted(1, ticket, Reply::default(), Vec::new());
    reply.ticket = None;
    assert_eq!(
        reply.effective_status(),
        V6Status::Unresolved,
        "缺新票的 Accepted 必须降为 Unresolved"
    );
    let mut reply = V6Reply::accepted(1, ticket, Reply::default(), Vec::new());
    reply.reply = None;
    assert_eq!(
        reply.effective_status(),
        V6Status::Unresolved,
        "缺原 Reply 的 Accepted 必须降为 Unresolved"
    );
    assert_eq!(V6Status::default(), V6Status::Unresolved);
    assert_eq!(V6Reply::default().status, V6Status::Unresolved);

    let accepted = V6Reply::accepted(1, ticket, Reply::default(), Vec::new());
    let mut value = serde_json::to_value(&accepted).expect("json");
    value.as_object_mut().unwrap().remove("status");
    assert!(
        serde_json::from_value::<V6Reply>(value).is_err(),
        "status 字段缺失必须解码失败,不能落回默认 Accepted"
    );

    let mut value = serde_json::to_value(&accepted).expect("json");
    value
        .as_object_mut()
        .unwrap()
        .insert("status".into(), 99.into());
    assert!(
        serde_json::from_value::<V6Reply>(value).is_err(),
        "未知结果码必须失败关闭"
    );

    let value = serde_json::json!({
        "seq": 1,
        "status": accepted.status,
        "reply": null,
        "actions": [],
        "deletion": null,
    });
    // serde 对 Option 缺字段按 None 处理;关键是可信读法必须降为
    // Unresolved,不能把缺票当成 Accepted。
    let decoded: V6Reply = serde_json::from_value(value).expect("Option 缺字段按 None");
    assert_eq!(decoded.effective_status(), V6Status::Unresolved);
    let value = serde_json::json!({
        "seq": 1,
        "status": accepted.status,
        "ticket": null,
        "reply": null,
        "actions": [],
        "deletion": null,
    });
    let decoded: V6Reply = serde_json::from_value(value).expect("null 票仍可解码");
    assert_eq!(decoded.effective_status(), V6Status::Unresolved);
}

#[test]
fn v6_page_ids_are_monotonic_and_sync_does_not_add_generation() {
    let mut server = V6Server::default();
    let ticket = v6_accept(&mut server, 7);
    assert_eq!(ticket.page_id, 0);

    let first = server.dispatch(
        &ticket,
        1,
        V6Intent::Input,
        &v6_key(7, 'n'),
        Reply {
            candidates: vec!["你".into(), "好".into()],
            page_size: 9,
            ..Reply::default()
        },
    );
    assert_eq!(first.status, V6Status::Accepted);
    let first_ticket = first.ticket.expect("first ticket");
    assert_eq!(first_ticket.request_seq, 1);
    assert_eq!(first_ticket.input_gen, 1);
    assert_eq!(first_ticket.page_id, 1);
    assert_eq!(first_ticket.action_version, 1);
    assert_eq!(first_ticket.visible_gen, 1);
    assert_eq!(first.actions.len(), 2);

    let sync = server.dispatch(
        &first_ticket,
        2,
        V6Intent::Sync,
        &Request::Sync { session: 7 },
        Reply::default(),
    );
    assert_eq!(sync.status, V6Status::Accepted);
    let sync_ticket = sync.ticket.expect("sync ticket");
    assert_eq!(sync_ticket.request_seq, 2);
    assert_eq!(sync_ticket.input_gen, 1, "Sync 不推进输入代次");
    assert_eq!(sync_ticket.page_id, 1, "Sync 不换页");
    assert_eq!(sync_ticket.action_version, 1, "Sync 不推进动作版本");
    assert_eq!(sync_ticket.visible_gen, 1, "Sync 不推进可见代次");
    assert_eq!(sync.actions, first.actions, "同页动作表按原顺序返回");

    let paged = server.dispatch(
        &sync_ticket,
        3,
        V6Intent::Page,
        &Request::Page {
            session: 7,
            delta: 1,
        },
        Reply {
            candidates: vec!["你".into()],
            ..Reply::default()
        },
    );
    assert_eq!(paged.status, V6Status::Accepted);
    let paged_ticket = paged.ticket.expect("page ticket");
    assert_eq!(paged_ticket.page_id, 2, "明确翻页单调签发新页");
    assert_eq!(paged_ticket.input_gen, 1, "翻页不冒充新输入");
    assert_eq!(paged_ticket.action_version, 2);
    assert!(server.page(1).is_some(), "旧页动作表必须保留");
    assert!(server.page(2).is_some());
}

#[test]
fn v6_action_table_compares_full_text_not_hashes() {
    let mut server = V6Server::default();
    let ticket = v6_accept(&mut server, 2);
    let part = CommitPart::new(
        WireCommitId {
            instance: 13,
            counter: 1,
        },
        "你",
        0,
    );
    let reply = Reply {
        commits: vec!["你".into()],
        commit_parts: vec![part],
        candidates: vec!["你".into(), "好".into()],
        ..Reply::default()
    };
    let accepted = server.dispatch(&ticket, 1, V6Intent::Input, &v6_key(2, 'n'), reply);
    assert_eq!(accepted.status, V6Status::Accepted);
    assert_eq!(accepted.actions.len(), 3, "两个候选 + 一个提交片段");
    let table = server.current_page().expect("current page");
    for action in table.actions() {
        let start = action.byte_start as usize;
        let end = action.byte_end as usize;
        assert_eq!(&table.source()[start..end], action.text.as_bytes());
    }
    assert_eq!(accepted.actions[0].kind, V6ActionKind::Pick);
    assert_eq!(accepted.actions[0].text, "你");
    assert_eq!(accepted.actions[0].unit, V6ConsumeUnit::Utf16);
    assert_eq!(accepted.actions[0].remaining, 1);
    assert_eq!(accepted.actions[2].kind, V6ActionKind::Commit);
    assert_eq!(accepted.actions[2].page_ordinal, 2);

    table.resolve(&accepted.actions[0]).expect("完整动作可解析");

    // 同序号、同字节范围,只换正文:必须失败。仅比哈希或只比序号都会漏掉。
    let mut forged = accepted.actions[0].clone();
    forged.text = "好".into();
    assert_eq!(
        table.resolve(&forged),
        Err(V6Rejection::ActionMismatch),
        "同序号不同正文必须拒绝"
    );
    let mut out_of_range = accepted.actions[0].clone();
    out_of_range.page_ordinal = 99;
    assert_eq!(
        table.resolve(&out_of_range),
        Err(V6Rejection::MissingAction)
    );
    assert_eq!(
        table.resolve_slot(2),
        Err(V6Rejection::MissingAction),
        "提交片段不是候选槽位"
    );
}

#[test]
fn v6_sequence_replay_gap_and_stale_tickets_are_rejected_without_advancing() {
    let mut server = V6Server::default();
    let ticket = v6_accept(&mut server, 3);
    let first = server.dispatch(
        &ticket,
        1,
        V6Intent::Input,
        &v6_key(3, 'n'),
        Reply {
            candidates: vec!["你".into()],
            ..Reply::default()
        },
    );
    assert_eq!(first.status, V6Status::Accepted);
    let first_ticket = first.ticket.expect("first");
    assert_eq!(server.last_ticket(), Some(first_ticket));

    // 重放旧票与旧序号。
    let replay = server.dispatch(
        &ticket,
        1,
        V6Intent::Input,
        &v6_key(3, 'n'),
        Reply::default(),
    );
    assert_eq!(replay.status, V6Status::Duplicate);
    assert_eq!(server.last_ticket(), Some(first_ticket), "拒绝不推进票据");

    // 跳号。
    let gap = server.dispatch(
        &first_ticket,
        3,
        V6Intent::Sync,
        &Request::Sync { session: 3 },
        Reply::default(),
    );
    assert_eq!(gap.status, V6Status::Denied);
    assert_eq!(gap.effective_status(), V6Status::Denied);

    // 旧连接/旧实例。
    let stale = V6Ticket {
        connection_id: first_ticket.connection_id + 1,
        ..first_ticket
    };
    let stale_reply = server.dispatch(
        &stale,
        2,
        V6Intent::Sync,
        &Request::Sync { session: 3 },
        Reply::default(),
    );
    assert_eq!(stale_reply.status, V6Status::Stale);

    // 正确后继仍然可用。
    let sync = server.dispatch(
        &first_ticket,
        2,
        V6Intent::Sync,
        &Request::Sync { session: 3 },
        Reply::default(),
    );
    assert_eq!(sync.status, V6Status::Accepted);
    assert_eq!(sync.ticket.expect("sync").request_seq, 2);

    // 序号溢出。
    let overflow = V6Ticket {
        request_seq: u64::MAX,
        ..first_ticket
    };
    assert_eq!(overflow.checked_next(u64::MAX), None);
}

#[test]
fn v6_unknown_version_and_missing_capability_fail_closed() {
    let mut server = V6Server::default();
    let denied = server.accept(7, 1, "host.exe", CapabilitySet::SERVER_INTERNAL);
    assert_eq!(denied.status, V6Status::Denied);
    assert!(denied.ticket.is_none());
    assert!(!server.is_accepted(), "失败不能启动 v6");

    let basic_server = {
        let mut server = V6Server::default();
        let ticket = server.accept(5, 1, "host.exe", CapabilitySet::SERVER_INTERNAL);
        assert_eq!(ticket.status, V6Status::Accepted);
        let ticket = ticket.ticket.expect("v5 仍可基础打字");
        assert_eq!(ticket.capability_mask, CapabilitySet::BASIC_INPUT);
        assert!(!ticket.allows(CapabilitySet::MANAGE));
        let manage = server.dispatch(
            &ticket,
            1,
            V6Intent::Manage,
            &Request::ReloadConfig,
            Reply::default(),
        );
        assert_eq!(manage.status, V6Status::Denied, "旧版本不能管理");
        assert_eq!(server.last_ticket(), Some(ticket));
        server
    };
    assert_eq!(basic_server.wire_version(), 5);

    // v6 请求全部能力时可管理;未请求管理时仍不自动授予。
    let mut server = V6Server::default();
    let ticket = v6_accept(&mut server, 1);
    assert!(ticket.allows(CapabilitySet::MANAGE));
    let mut limited = V6Server::default();
    let limited_ticket = limited.accept(
        6,
        1,
        "host.exe",
        CapabilitySet::BASIC_INPUT.union(CapabilitySet::PERSONAL_READ),
    );
    let limited_ticket = limited_ticket.ticket.expect("v6 limited");
    assert!(limited_ticket.allows(CapabilitySet::PERSONAL_READ));
    assert!(!limited_ticket.allows(CapabilitySet::MANAGE));
    assert!(!limited_ticket.allows(CapabilitySet::PERSONAL_WRITE));
}

#[test]
fn v6_host_ack_checks_the_original_batch_item_by_item() {
    let mut server = V6Server::default();
    let ticket = v6_accept(&mut server, 4);
    let part = CommitPart::new(
        WireCommitId {
            instance: 13,
            counter: 7,
        },
        "好",
        0,
    );
    let meta = CommitBatchMeta {
        session: 4,
        incarnation: ticket.instance_gen,
        focus_epoch: ticket.focus_epoch,
        batch_id: 41,
    };
    let issued = server.dispatch(
        &ticket,
        1,
        V6Intent::Input,
        &v6_key(4, 'h'),
        Reply {
            commits: vec!["好".into()],
            commit_parts: vec![part.clone()],
            commit_batch: Some(meta),
            ..Reply::default()
        },
    );
    assert_eq!(issued.status, V6Status::Accepted);
    let issued_ticket = issued.ticket.expect("issued ticket");
    assert_eq!(issued_ticket.request_seq, 1);

    let good = V6HostAckBatch {
        batch_id: 41,
        proofs: vec![V6CommitProof {
            commit_id: part.commit_id,
            ordinal: 0,
            utf16_len: part.utf16_len,
            proof: WireWriteProof::Applied,
        }],
    };

    // 原批次之外：未知批次。
    let unknown = server.host_ack(
        &issued_ticket,
        2,
        &issued_ticket,
        &V6HostAckBatch {
            batch_id: 99,
            ..good.clone()
        },
    );
    assert_eq!(unknown.status, V6Status::Unresolved);

    // 原签发票不对。
    let wrong_issued = server.host_ack(&issued_ticket, 2, &ticket, &good);
    assert_eq!(wrong_issued.status, V6Status::Stale);

    // 逐项核对失败:ordinal / utf16_len / 顺序 / 多一项。
    for forged in [
        V6HostAckBatch {
            batch_id: 41,
            proofs: vec![V6CommitProof {
                ordinal: 1,
                ..good.proofs[0]
            }],
        },
        V6HostAckBatch {
            batch_id: 41,
            proofs: vec![V6CommitProof {
                utf16_len: 2,
                ..good.proofs[0]
            }],
        },
        V6HostAckBatch {
            batch_id: 41,
            proofs: vec![V6CommitProof {
                commit_id: WireCommitId {
                    instance: 13,
                    counter: 8,
                },
                ..good.proofs[0]
            }],
        },
        V6HostAckBatch {
            batch_id: 41,
            proofs: vec![good.proofs[0], good.proofs[0]],
        },
    ] {
        let reply = server.host_ack(&issued_ticket, 2, &issued_ticket, &forged);
        assert_eq!(
            reply.status,
            V6Status::Denied,
            "伪造批次必须逐项拒绝: {forged:?}"
        );
        assert_eq!(server.last_ticket(), Some(issued_ticket));
    }

    let accepted = server.host_ack(&issued_ticket, 2, &issued_ticket, &good);
    assert_eq!(accepted.status, V6Status::Accepted);
    let ack_ticket = accepted.ticket.expect("ack ticket");
    assert_eq!(ack_ticket.request_seq, 2);
    assert_eq!(server.last_ticket(), Some(ack_ticket));

    let duplicate = server.host_ack(&ack_ticket, 3, &issued_ticket, &good);
    assert_eq!(duplicate.status, V6Status::Duplicate);
}

#[test]
fn v6_deletion_receipt_is_server_generated_and_metadata_only() {
    let mut server = V6Server::default();
    let initial = server.deletion_receipt();
    assert!(initial.is_empty());
    assert_eq!(initial.status, V6DeletionStatus::NotDeployed);
    let recorded = server.record_deletion(9, 1200, V6DeletionLevel::Logical);
    assert_eq!(recorded.status, V6DeletionStatus::Applied);
    assert_eq!(recorded.generation, 9);
    assert_eq!(recorded.watermark, 1200);
    assert_eq!(recorded.level, V6DeletionLevel::Logical);
    assert_eq!(server.deletion_receipt(), recorded);

    let value = serde_json::to_value(recorded).expect("receipt json");
    let mut keys: Vec<_> = value.as_object().unwrap().keys().cloned().collect();
    keys.sort();
    assert_eq!(keys, ["generation", "level", "status", "watermark"]);

    // 线上请求外壳没有删除上报变体:客户端不能自报删除结果。
    let forged = serde_json::json!({
        "DeletionReceipt": {
            "status": "Applied",
            "generation": 9,
            "watermark": 1200,
            "level": "Physical"
        }
    });
    assert!(
        serde_json::from_value::<V6Request>(forged).is_err(),
        "客户端删除上报必须无入口"
    );
}

#[test]
fn v6_query_outcome_is_read_only_and_short_lived() {
    let mut server = V6Server::default();
    let ticket = v6_accept(&mut server, 5);
    let issued = server.dispatch(
        &ticket,
        1,
        V6Intent::Input,
        &v6_key(5, 'n'),
        Reply {
            commits: vec!["你".into()],
            candidates: vec!["你".into()],
            ..Reply::default()
        },
    );
    let issued_ticket = issued.ticket.expect("issued");
    let page_before = server.current_page().expect("page").page_id();
    let actions_before = server.actions();

    let queried = server.query_outcome(
        issued_ticket.connection_id,
        issued_ticket.instance_gen,
        issued_ticket.request_seq,
    );
    assert_eq!(queried.status, V6Status::Accepted);
    assert_eq!(queried.seq, issued_ticket.request_seq);
    assert_eq!(queried.ticket, Some(issued_ticket));
    assert_eq!(
        queried.reply.expect("read-only reply").commits,
        Vec::<String>::new()
    );
    assert!(queried.actions.is_empty(), "只读核实不恢复旧动作");
    assert_eq!(server.last_ticket(), Some(issued_ticket), "不推进票据");
    assert_eq!(server.current_page().expect("page").page_id(), page_before);
    assert_eq!(server.actions(), actions_before, "不恢复旧学习");

    let wrong_connection = server.query_outcome(
        issued_ticket.connection_id + 1,
        issued_ticket.instance_gen,
        issued_ticket.request_seq,
    );
    assert_eq!(wrong_connection.status, V6Status::Stale);
    let wrong_instance = server.query_outcome(
        issued_ticket.connection_id,
        issued_ticket.instance_gen + 1,
        issued_ticket.request_seq,
    );
    assert_eq!(wrong_instance.status, V6Status::Stale);
    let future = server.query_outcome(
        issued_ticket.connection_id,
        issued_ticket.instance_gen,
        issued_ticket.request_seq + 1,
    );
    assert_eq!(future.status, V6Status::Unresolved);

    // 超出短时窗口。
    let mut current = issued_ticket;
    for seq in 2..=12 {
        let reply = server.dispatch(
            &current,
            seq,
            V6Intent::Sync,
            &Request::Sync { session: 5 },
            Reply::default(),
        );
        assert_eq!(reply.status, V6Status::Accepted);
        current = reply.ticket.expect("sync ticket");
    }
    let old = server.query_outcome(
        issued_ticket.connection_id,
        issued_ticket.instance_gen,
        issued_ticket.request_seq,
    );
    assert_eq!(old.status, V6Status::Stale);
}

#[test]
fn v6_action_overflow_missing_action_and_truncation_have_positive_controls() {
    assert!(
        ActionId::from_source(
            0,
            V6ActionKind::Pick,
            b"abc",
            0,
            2,
            V6ConsumeUnit::Byte,
            2,
            "ab"
        )
        .is_ok()
    );
    assert_eq!(
        ActionId::from_source(
            0,
            V6ActionKind::Pick,
            b"abc",
            0,
            4,
            V6ConsumeUnit::Byte,
            4,
            "abc"
        ),
        Err(V6Rejection::ActionOverflow)
    );
    assert_eq!(
        ActionId::from_source(
            0,
            V6ActionKind::Pick,
            b"abc",
            3,
            2,
            V6ConsumeUnit::Byte,
            0,
            ""
        ),
        Err(V6Rejection::ActionOverflow)
    );
    assert_eq!(
        ActionId::from_source(
            0,
            V6ActionKind::Pick,
            b"abc",
            0,
            3,
            V6ConsumeUnit::Byte,
            3,
            "abd"
        ),
        Err(V6Rejection::ActionMismatch)
    );

    let reply = Reply {
        candidates: vec!["你".into()],
        ..Reply::default()
    };
    let table = V6PageTable::build(1, 1, &reply).expect("page");
    let mut missing = table.actions()[0].clone();
    missing.page_ordinal = 1;
    assert_eq!(table.resolve(&missing), Err(V6Rejection::MissingAction));

    // 页动作表超过帧上限时整页失败,不发布半张表。
    let huge = Reply {
        candidates: vec!["x".repeat(MAX_FRAME + 16)],
        ..Reply::default()
    };
    assert_eq!(
        V6PageTable::build(1, 1, &huge),
        Err(V6Rejection::PageTooLarge)
    );

    // v6 外壳:完整帧可解,截断必须失败。
    let ticket = v6_ticket(1);
    let request = V6Request::dispatch(ticket, 2, V6Intent::Input, v6_key(ticket.session_id, 'n'));
    let frame = encode(&request).expect("v6 frame");
    assert!(decode::<V6Request>(&frame[4..]).is_ok());
    let body = &frame[4..];
    assert!(
        decode::<V6Request>(&body[..body.len() - 1]).is_err(),
        "截断必须失败"
    );
    assert!(decode::<V6Request>(&[]).is_err());
}

#[test]
fn v6_wire_frames_are_isolated_from_v3_v4_v5() {
    assert_ne!(PIPE_NAME_V6, PIPE_NAME);
    assert_ne!(PIPE_NAME_V6, PIPE_NAME_V4);
    assert_ne!(PIPE_NAME_V6, PIPE_NAME_V3);
    assert_eq!(
        pipe_name_v6_for_suffix("abc"),
        format!("{PIPE_NAME_V6}.tabc")
    );

    let ticket = v6_ticket(1);
    let v6 = V6Request::dispatch(ticket, 2, V6Intent::Input, v6_key(ticket.session_id, 'n'));
    let v6_body = body(&v6);
    assert!(decode::<Request>(&v6_body).is_err(), "v6 不能喂给 v5");
    assert!(decode::<V3Request>(&v6_body).is_err(), "v6 不能喂给 v3");
    assert!(decode::<V4Request>(&v6_body).is_err(), "v6 不能喂给 v4");

    let old = Request::Context {
        session: 1,
        payload: ContextPayload {
            privacy: WirePrivacyState::Normal,
            ..ContextPayload::default()
        },
    };
    let old_body = body(&old);
    assert!(decode::<V6Request>(&old_body).is_err(), "v5 不能喂给 v6");

    let v3 = V3Request::Key {
        session: 1,
        key: KeyMsg::Letter('n'),
    };
    let v4 = V4Request::Key {
        session: 1,
        key: KeyMsg::Letter('n'),
    };
    assert!(decode::<V6Request>(&body(&v3)).is_err(), "v3 不能喂给 v6");
    assert!(decode::<V6Request>(&body(&v4)).is_err(), "v4 不能喂给 v6");
}

#[test]
fn v5_frames_are_frozen_before_v6_is_added() {
    let request = Request::Key {
        session: 7,
        key: KeyMsg::Letter('n'),
    };
    let reply = Reply {
        commits: vec!["你".into()],
        commit_parts: vec![CommitPart::new(
            WireCommitId {
                instance: 9,
                counter: 1,
            },
            "你",
            0,
        )],
        preedit: "ni".into(),
        chinese: true,
        fullwidth: true,
        passthrough: false,
        groups: vec![("a".into(), 1)],
        user: "u".into(),
        user_entries: 2,
        status: None,
        candidates: vec!["你".into(), "尼".into()],
        page: 1,
        page_size: 9,
        highlight: 1,
        publication_revision: 42,
        commit_batch: None,
        ext: None,
    };
    assert_eq!(hex(&body(&request)), "010700016e");
    assert_eq!(
        hex(&body(&reply)),
        "0103e4bda001090103e4bda00100026e6901010001016101017502000203e4bda003e5b0bc0109012a0000"
    );
}

#[test]
fn v6_session_binding_and_control_requests_need_no_page() {
    let mut server = V6Server::default();
    let ticket = v6_accept(&mut server, 7);

    // 焦点/模式这类控制请求不是页内动作,首条输入前也必须可用。
    let focus = server.dispatch(
        &ticket,
        1,
        V6Intent::Control,
        &Request::Focus {
            session: 7,
            focused: true,
        },
        Reply::default(),
    );
    assert_eq!(focus.status, V6Status::Accepted);
    let focus_ticket = focus.ticket.expect("focus ticket");
    assert_eq!(focus_ticket.page_id, 0);
    assert_eq!(focus_ticket.focus_epoch, 1);

    // 已验票不能拿去给另一个会话发请求。
    let wrong_session = server.dispatch(
        &focus_ticket,
        2,
        V6Intent::Control,
        &Request::Focus {
            session: 8,
            focused: false,
        },
        Reply::default(),
    );
    assert_eq!(wrong_session.status, V6Status::Stale);
    assert_eq!(server.last_ticket(), Some(focus_ticket));

    let ok = server.dispatch(
        &focus_ticket,
        2,
        V6Intent::Control,
        &Request::Focus {
            session: 7,
            focused: false,
        },
        Reply::default(),
    );
    assert_eq!(ok.status, V6Status::Accepted);
}
