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
