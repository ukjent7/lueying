//! `bidirectional` 模块的单元测试:二进制格式、四段输入、意图、反事实与隐私。

use std::sync::Arc;

use lueying_ranking::{
    Candidate, CandidateId, CandidatePool, CompletionStatus, EditIntent, FrameIdentity,
    ModelEvidence, PoolRevision, ScoreBudget, ScoreCandidate, ScoreRequest, SurroundingContext,
};

use super::*;

fn frame() -> FrameIdentity {
    FrameIdentity::new(PoolRevision(3), 9, 2, 5)
}

fn candidates(texts: &[&str]) -> Vec<ScoreCandidate> {
    texts
        .iter()
        .enumerate()
        .map(|(index, text)| ScoreCandidate::new(CandidateId(index as u32), *text))
        .collect()
}

fn pool_for(texts: &[&str]) -> CandidatePool {
    CandidatePool::with_candidates(
        PoolRevision(3),
        texts
            .iter()
            .map(|text| Candidate::new(*text, lueying_ranking::Source::Dictionary)),
    )
}

/// 允许本帧使用右文、并带原始击键串的请求。
fn request(
    context: SurroundingContext,
    intent: EditIntent,
    input_raw: &str,
    texts: &[&str],
) -> ScoreRequest {
    ScoreRequest::new(frame(), context, candidates(texts))
        .with_edit_intent(intent)
        .with_input_raw(input_raw)
        .with_budget(ScoreBudget {
            allow_right_context: true,
            ..ScoreBudget::default()
        })
}

fn scorer() -> BidirectionalScorer {
    BidirectionalScorer::new(Arc::new(BidirectionalModel::deterministic()), 7)
}

fn logit(batch: &ScoreBatch, id: CandidateId) -> f64 {
    batch
        .get(id)
        .and_then(|evidence| evidence.bidirectional_logit)
        .expect("bidirectional logit")
}

#[test]
fn the_binary_format_round_trips_bit_for_bit() {
    let model = BidirectionalModel::deterministic();
    let bytes = model.encode();
    assert_eq!(bytes.len(), model.encoded_len());
    assert_eq!(&bytes[..4], &MODEL_MAGIC);
    assert_eq!(
        u32::from_le_bytes(bytes[4..8].try_into().unwrap()),
        MODEL_FORMAT_VERSION
    );
    let decoded = BidirectionalModel::decode(&bytes).expect("decode");
    assert_eq!(decoded, model);
    assert_eq!(decoded.encode(), bytes);

    // 同一输入在往返后给出逐位相同的分。
    let input = BidirectionalInput {
        left: "我喜欢",
        input_raw: "ni",
        candidate: "你好",
        right: "的天气",
        intent: EditIntent::Insert,
    };
    assert_eq!(
        decoded.score(&input).logit.to_bits(),
        model.score(&input).logit.to_bits()
    );
    // 序列化结果确定:再编一次还是同一份字节。
    assert_eq!(model.encode(), bytes);
}

#[test]
fn a_corrupted_or_truncated_file_is_rejected() {
    let model = BidirectionalModel::deterministic();
    let bytes = model.encode();

    // 截断:每一个前缀都必须被拒绝,不能读出半个模型。
    for cut in [0, 3, 20, 56, 57, 100, bytes.len() - 9, bytes.len() - 1] {
        let error = BidirectionalModel::decode(&bytes[..cut]);
        assert!(error.is_err(), "prefix {cut} must not decode");
    }
    // 尾部多余字节(校验和只覆盖声明部分,这里连校验和一起错位)。
    let mut extended = bytes.clone();
    extended.push(0);
    assert!(BidirectionalModel::decode(&extended).is_err());

    // 魔数被改。
    let mut bad = bytes.clone();
    bad[0] = b'X';
    assert!(matches!(
        BidirectionalModel::decode(&bad),
        Err(BidirectionalModelError::ChecksumMismatch { .. })
    ));

    // 改一个权重字节但不改校验和:必须被校验和拦住。
    let mut bad = bytes.clone();
    let at = bytes.len() - 20;
    bad[at] ^= 0x40;
    assert!(matches!(
        BidirectionalModel::decode(&bad),
        Err(BidirectionalModelError::ChecksumMismatch { .. })
    ));
}

#[test]
fn decode_rejects_bad_versions_bounds_and_non_finite_weights() {
    let model = BidirectionalModel::deterministic();

    // 逐段构造:先改字段,再补一个正确校验和,确保被拒的理由是字段本身。
    fn with_checksum(mut body: Vec<u8>) -> Vec<u8> {
        let checksum = fnv1a64(&body);
        body.extend_from_slice(&checksum.to_le_bytes());
        body
    }
    let body = {
        let bytes = model.encode();
        bytes[..bytes.len() - CHECKSUM_BYTES].to_vec()
    };

    // 版本不符。
    let mut bad = body.clone();
    bad[4..8].copy_from_slice(&99u32.to_le_bytes());
    assert!(matches!(
        BidirectionalModel::decode(&with_checksum(bad)),
        Err(BidirectionalModelError::UnsupportedVersion {
            found: 99,
            supported: MODEL_FORMAT_VERSION
        })
    ));

    // 特征桶越界。
    let mut bad = body.clone();
    bad[8..12].copy_from_slice(&(MAX_FEATURE_BUCKETS + 1).to_le_bytes());
    assert!(matches!(
        BidirectionalModel::decode(&with_checksum(bad)),
        Err(BidirectionalModelError::BucketCountOutOfRange {
            field: "feature_buckets",
            ..
        })
    ));

    // 交互桶为 0。
    let mut bad = body.clone();
    bad[12..16].copy_from_slice(&0u32.to_le_bytes());
    assert!(matches!(
        BidirectionalModel::decode(&with_checksum(bad)),
        Err(BidirectionalModelError::BucketCountOutOfRange {
            field: "interaction_buckets",
            ..
        })
    ));

    // 词表长度超过上限。
    let mut bad = body.clone();
    bad[16..20].copy_from_slice(&((MAX_VOCABULARY + 1) as u32).to_le_bytes());
    assert!(matches!(
        BidirectionalModel::decode(&with_checksum(bad)),
        Err(BidirectionalModelError::VocabularyTooLarge { .. })
    ));

    // 段偏置里的 NaN。
    let mut bad = body.clone();
    bad[20..24].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(matches!(
        BidirectionalModel::decode(&with_checksum(bad)),
        Err(BidirectionalModelError::NonFiniteWeight { field: "bias", .. })
    ));

    // 意图偏置里的无穷大。
    let mut bad = body.clone();
    bad[40..44].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert!(matches!(
        BidirectionalModel::decode(&with_checksum(bad)),
        Err(BidirectionalModelError::NonFiniteWeight {
            field: "intent_bias",
            ..
        })
    ));

    // 词表乱序。
    let mut bad = body.clone();
    let first = FIXED_HEADER_BYTES;
    bad[first..first + 4].copy_from_slice(&('z' as u32).to_le_bytes());
    bad[first + 8..first + 12].copy_from_slice(&('a' as u32).to_le_bytes());
    assert!(matches!(
        BidirectionalModel::decode(&with_checksum(bad)),
        Err(BidirectionalModelError::VocabularyNotSorted { index: 1 })
    ));

    // 词表特征桶越界。
    let mut bad = body.clone();
    bad[first + 4..first + 8].copy_from_slice(&u32::MAX.to_le_bytes());
    assert!(matches!(
        BidirectionalModel::decode(&with_checksum(bad)),
        Err(BidirectionalModelError::VocabularyBucketOutOfRange { index: 0, .. })
    ));

    // 一个真正的权重 NaN(左文权重表第一个)。
    let mut bad = body.clone();
    let weights_at = FIXED_HEADER_BYTES + model.vocabulary_len() * VOCAB_ENTRY_BYTES;
    bad[weights_at..weights_at + 4].copy_from_slice(&f32::NAN.to_le_bytes());
    assert!(matches!(
        BidirectionalModel::decode(&with_checksum(bad)),
        Err(BidirectionalModelError::NonFiniteWeight { field: "left", .. })
    ));
}

#[test]
fn all_four_input_segments_move_the_bidirectional_logit() {
    let model = BidirectionalModel::deterministic();
    let base = BidirectionalInput {
        left: "我喜欢",
        input_raw: "ni",
        candidate: "你好",
        right: "的天气",
        intent: EditIntent::Insert,
    };
    let baseline = model.score(&base).logit;

    // 每一段单独换掉都必须改变分数:四段是真的分开编码的。
    for changed in [
        BidirectionalInput {
            left: "他喜欢",
            ..base
        },
        BidirectionalInput {
            input_raw: "ta",
            ..base
        },
        BidirectionalInput {
            candidate: "你吗",
            ..base
        },
        BidirectionalInput {
            right: "吗",
            ..base
        },
    ] {
        assert_ne!(
            model.score(&changed).logit.to_bits(),
            baseline.to_bits(),
            "segment change must move the logit: {changed:?}"
        );
    }
    // 空段只返回偏置,不编造特征。
    let empty = BidirectionalInput {
        left: "",
        input_raw: "",
        candidate: "你好",
        right: "",
        intent: EditIntent::Continuation,
    };
    assert!(model.score(&empty).logit.is_finite());
}

#[test]
fn every_edit_intent_produces_its_own_bias_and_intent_head() {
    let model = BidirectionalModel::deterministic();
    let mut logits = Vec::new();
    let mut heads = Vec::new();
    for intent in [
        EditIntent::Continuation,
        EditIntent::Insert,
        EditIntent::ReplaceSelection,
        EditIntent::LocalCompletion,
    ] {
        let scored = model.score(&BidirectionalInput {
            left: "我喜欢",
            input_raw: "ni",
            candidate: "你好",
            right: "的天气",
            intent,
        });
        // 意图头给出四维 logits,经稳定 softmax 之后才是一个分布。
        let evidence = ModelEvidence {
            intent_logits: Some(scored.intent_logits),
            ..ModelEvidence::default()
        };
        let distribution = evidence.intent_distribution().expect("finite logits");
        assert!((distribution.iter().sum::<f32>() - 1.0).abs() < 1.0e-6);
        logits.push(scored.logit);
        heads.push(scored.intent_logits);
    }
    // 四种意图的判别分互不相同(意图偏置真的进入了判别式)。
    for (index, value) in logits.iter().enumerate() {
        for (other, other_value) in logits.iter().enumerate() {
            if index != other {
                assert_ne!(
                    value.to_bits(),
                    other_value.to_bits(),
                    "意图 {index} 与 {other} 给出了同一个判别分"
                );
            }
        }
    }
    // 意图头只读上下文:同一份四段输入下,预测分布与本次意图无关(逐位相同)。
    for head in &heads[1..] {
        assert_eq!(head.map(f32::to_bits), heads[0].map(f32::to_bits));
    }
    // 上下文变了,预测分布跟着变:右文是否存在是真的输入特征。
    let no_right = model.score(&BidirectionalInput {
        left: "我喜欢",
        input_raw: "ni",
        candidate: "你好",
        right: "",
        intent: EditIntent::Continuation,
    });
    assert_ne!(
        no_right.intent_logits.map(f32::to_bits),
        heads[0].map(f32::to_bits),
        "意图头必须真的读右文特征"
    );
}

#[test]
fn the_right_side_can_reverse_the_candidate_order() {
    let model = BidirectionalModel::deterministic();
    let score = |candidate: &str, right: &str| {
        model
            .score(&BidirectionalInput {
                left: "我喜欢",
                input_raw: "ni",
                candidate,
                right,
                intent: EditIntent::Insert,
            })
            .logit
    };
    let (a, b) = ("你好", "你吗");
    // 左文与输入完全相同,只有右文变化。
    let mut flipped = None;
    for right in [
        "的天气",
        "吗",
        "们",
        "这",
        "是",
        "的",
        "啊",
        "吧",
        "了",
        "的天气吗",
    ] {
        let with_right_a = score(a, right) - score(b, right);
        if flipped.is_none() {
            flipped = Some((right, with_right_a));
            continue;
        }
        let (first_right, first_delta) = flipped.unwrap();
        if first_delta.signum() != with_right_a.signum() && with_right_a != 0.0 {
            assert_ne!(
                score(a, right).to_bits(),
                score(b, right).to_bits(),
                "右文 {right} 下两个候选必须分开"
            );
            // 反事实成立:同一对候选,只因右文不同而排名翻转。
            assert!(
                first_delta * with_right_a < 0.0,
                "{first_right} 与 {right} 应给出相反的相对次序"
            );
            return;
        }
    }
    panic!("没有任何右文能翻转候选对:双向交互项没有接进判别式");
}

#[test]
fn a_sentence_start_interaction_still_reads_the_right_side() {
    // 句首补词(RightOnly):左文确认为空。左文签名固定为 0,但右文 × 候选
    // 仍然参与交互——否则句首场景的右文完全不影响判别。
    let model = BidirectionalModel::deterministic();
    let candidate = vec![2u32, 4, 6];
    let mut seen = std::collections::BTreeSet::new();
    for right in [vec![1u32, 3, 5], vec![7, 1, 3], vec![9, 11], vec![2, 4, 6]] {
        seen.insert(model.interaction(&[], &right, &candidate).to_bits());
        // 同一输入必须永远给同一组比特。
        assert_eq!(
            model.interaction(&[], &right, &candidate).to_bits(),
            model.interaction(&[], &right, &candidate).to_bits()
        );
    }
    assert!(seen.len() > 1, "句首交互必须随右文变化,不能退化成常数偏置");
    // 右文为空时仍然只返回交互偏置,不编造交互。
    assert_eq!(
        model.interaction(&[], &[], &candidate),
        model.bias.interaction
    );
    assert_eq!(model.interaction(&[], &[1, 2], &[]), model.bias.interaction);
    // 有左文时行为不变:仍由左文签名参与哈希。
    assert_ne!(
        model.interaction(&[3, 5], &[1, 3, 5], &candidate).to_bits(),
        model.interaction(&[], &[1, 3, 5], &candidate).to_bits()
    );
}

#[test]
fn replacement_intent_never_uses_the_replaced_text_as_right_context() {
    // 用户选中了「讨厌」;选区之后的真实右文是「的天气」。
    let context = SurroundingContext::for_replacement("我喜欢", "的天气");
    assert_eq!(context.edit_intent, EditIntent::ReplaceSelection);
    let mut scorer = scorer();
    let batch = scorer.score_request(&request(
        context,
        EditIntent::ReplaceSelection,
        "ta",
        &["你好"],
    ));
    let scored = logit(&batch, CandidateId(0));

    // 与直接按「右文 = 的天气」算出来的完全一致。
    let model = BidirectionalModel::deterministic();
    let expected = model
        .score(&BidirectionalInput {
            left: "我喜欢",
            input_raw: "ta",
            candidate: "你好",
            right: "的天气",
            intent: EditIntent::ReplaceSelection,
        })
        .logit;
    assert_eq!(scored.to_bits(), expected.to_bits());

    // 如果谁把被替换的选区文本当成右文,分数会明显不同 —— 这正是要防的误判。
    let polluted = model
        .score(&BidirectionalInput {
            left: "我喜欢",
            input_raw: "ta",
            candidate: "你好",
            right: "讨厌",
            intent: EditIntent::ReplaceSelection,
        })
        .logit;
    assert_ne!(scored.to_bits(), polluted.to_bits());
}

#[test]
fn private_input_masks_both_sides() {
    let mut scorer = scorer();
    let mut private = SurroundingContext::with_right("我喜欢", "的天气");
    private.private = true;
    let masked = scorer.score_request(&request(private, EditIntent::Insert, "ni", &["你好"]));
    // 私密:两侧正文都不参与,只剩 [INPUT] + [CANDIDATE] + 意图。
    let model = BidirectionalModel::deterministic();
    let expected = model
        .score(&BidirectionalInput {
            left: "",
            input_raw: "ni",
            candidate: "你好",
            right: "",
            intent: EditIntent::Insert,
        })
        .logit;
    assert_eq!(logit(&masked, CandidateId(0)).to_bits(), expected.to_bits());

    // 换一份完全不同(更敏感)的宿主正文,私密下的分数一个比特都不变。
    let mut other = SurroundingContext::with_right("讨厌的密码", "账户余额");
    other.private = true;
    let again = scorer.score_request(&request(other, EditIntent::Insert, "ni", &["你好"]));
    assert_eq!(
        logit(&masked, CandidateId(0)).to_bits(),
        logit(&again, CandidateId(0)).to_bits()
    );
}

#[test]
fn a_private_context_has_no_usable_right_side_either() {
    // `ContextSide` 本身不因私密而改变;屏蔽发生在评分器边界。
    let mut context = SurroundingContext::with_right("我喜欢", "的天气");
    context.private = true;
    assert!(has_usable_right(&context), "宿主事实本身没变");
    // 但评分器只喂空右文(见上一个测试),不会把私密正文送进模型。
    let mut unknown = SurroundingContext::left_only("我喜欢");
    unknown.private = true;
    assert!(!has_usable_right(&unknown));
}

#[test]
fn evidence_never_pretends_to_be_an_ar_score() {
    let mut scorer = scorer();
    let texts = ["你好", "你吗", "很好"];
    let batch = scorer.score_request(&request(
        SurroundingContext::with_right("我喜欢", "的天气"),
        EditIntent::Insert,
        "ni",
        &texts,
    ));
    assert_eq!(batch.model_revision, 7);
    assert_eq!(batch.completion_status, CompletionStatus::Complete);
    for (index, (_, evidence)) in batch.scores.iter().enumerate() {
        assert_eq!(evidence.candidate_logp_sum, None, "candidate {index}");
        assert_eq!(evidence.candidate_tokens, 0);
        assert_eq!(evidence.right_logp_sum, None);
        assert_eq!(evidence.right_baseline_logp_sum, None);
        assert_eq!(evidence.right_tokens, 0);
        assert_eq!(evidence.right_continuation_gain(), None);
        assert!(evidence.bidirectional_logit.is_some_and(f64::is_finite));
        assert!(
            evidence
                .confidence
                .is_some_and(|value| (0.0..=1.0).contains(&value))
        );
        assert!(evidence.intent_logits.is_some());
        assert!(evidence.known_ratio > 0.0);
        // 双向 logit 不是 AR 分:平均值路径拿不到任何值。
        assert_eq!(evidence.candidate_mean_logp(), None);
    }
    // 批次的严格校验必须放行纯双向证据。
    assert_eq!(
        batch.validate(&frame(), &pool_for(&texts)),
        Ok(()),
        "纯双向批次必须能通过 ScoreBatch::validate"
    );
}

#[test]
fn an_unreadable_candidate_stays_unscored() {
    let mut scorer = scorer();
    // 全是不认识的字符:没有双向分,known_ratio 为 0,不能假装评过分。
    let batch = scorer.score_request(&request(
        SurroundingContext::with_right("我喜欢", "的天气"),
        EditIntent::Insert,
        "ni",
        &["xyz", "你好"],
    ));
    let unknown = batch.scores[0].1;
    assert_eq!(unknown.bidirectional_logit, None);
    assert_eq!(unknown.intent_logits, None);
    assert_eq!(unknown.confidence, None);
    assert_eq!(unknown.known_ratio.to_bits(), 0f32.to_bits());
    assert!(!unknown.has_model_outputs());
    assert!(batch.scores[1].1.bidirectional_logit.is_some());
    // 部分认识的字仍然评分,known_ratio 如实反映。
    let batch = scorer.score_request(&request(
        SurroundingContext::default(),
        EditIntent::Continuation,
        "ni",
        &["你好x"],
    ));
    assert!(batch.scores[0].1.bidirectional_logit.is_some());
    assert!((batch.scores[0].1.known_ratio - 2.0 / 3.0).abs() < 1.0e-6);
}

#[test]
fn the_budget_truncates_candidates_and_trie_nodes_in_order() {
    let mut scorer = scorer();
    let mut capped = request(
        SurroundingContext::default(),
        EditIntent::Continuation,
        "ni",
        &["你好", "你吗", "很好"],
    );
    capped.budget.max_candidates = 2;
    let batch = scorer.score_request(&capped);
    assert_eq!(batch.scores.len(), 2);
    assert_eq!(batch.scores[0].0, CandidateId(0));
    assert_eq!(batch.scores[1].0, CandidateId(1));
    assert_eq!(batch.completion_status, CompletionStatus::PartialBudget);

    // 「你好」占「你」「你好」两个节点;「你吗」只剩一个节点位置。
    let mut trie = request(
        SurroundingContext::default(),
        EditIntent::Continuation,
        "ni",
        &["你好", "你吗"],
    );
    trie.budget.max_trie_nodes = 2;
    let batch = scorer.score_request(&trie);
    assert_eq!(batch.scores.len(), 1);
    assert_eq!(batch.scores[0].0, CandidateId(0));
    assert_eq!(batch.completion_status, CompletionStatus::PartialBudget);
}

#[test]
fn a_zero_revision_reports_unavailable_without_outputs() {
    let mut scorer = BidirectionalScorer::new(Arc::new(BidirectionalModel::deterministic()), 0);
    let batch = scorer.score_request(&request(
        SurroundingContext::with_right("我喜欢", "的天气"),
        EditIntent::Insert,
        "ni",
        &["你好", "xyz"],
    ));
    assert_eq!(batch.model_revision, 0);
    assert_eq!(batch.completion_status, CompletionStatus::Unavailable);
    for (_, evidence) in &batch.scores {
        assert_eq!(evidence.bidirectional_logit, None);
        assert!(!evidence.has_model_outputs());
    }
}

#[test]
fn the_frame_budget_gates_the_right_side() {
    let mut scorer = scorer();
    let mut without_right = request(
        SurroundingContext::with_right("我喜欢", "的天气"),
        EditIntent::Insert,
        "ni",
        &["你好"],
    );
    without_right.budget.allow_right_context = false;
    let batch = scorer.score_request(&without_right);
    let model = BidirectionalModel::deterministic();
    let expected = model
        .score(&BidirectionalInput {
            left: "我喜欢",
            input_raw: "ni",
            candidate: "你好",
            right: "",
            intent: EditIntent::Insert,
        })
        .logit;
    assert_eq!(logit(&batch, CandidateId(0)).to_bits(), expected.to_bits());

    // 未知右文与确认空右文完全等价:都不产生右文特征。
    let unknown = scorer.score_request(&request(
        SurroundingContext::left_only("我喜欢"),
        EditIntent::Insert,
        "ni",
        &["你好"],
    ));
    let empty = scorer.score_request(&request(
        SurroundingContext::with_right("我喜欢", ""),
        EditIntent::Insert,
        "ni",
        &["你好"],
    ));
    assert_eq!(
        logit(&unknown, CandidateId(0)).to_bits(),
        logit(&empty, CandidateId(0)).to_bits()
    );
}

#[test]
fn scoring_is_deterministic_across_instances() {
    let texts = ["你好", "你吗", "很好"];
    let context = SurroundingContext::with_right("我喜欢", "的天气");
    let mut first = scorer();
    let mut second = scorer();
    let a = first.score_request(&request(context.clone(), EditIntent::Insert, "ni", &texts));
    let b = second.score_request(&request(context, EditIntent::Insert, "ni", &texts));
    assert_eq!(a, b);
    for id in [CandidateId(0), CandidateId(1), CandidateId(2)] {
        assert_eq!(logit(&a, id).to_bits(), logit(&b, id).to_bits());
    }
    assert!(BidirectionalScorer::capabilities().supports_bidirectional);
    assert!(BidirectionalScorer::capabilities().supports_right_context);
    assert!(BidirectionalScorer::capabilities().supports_intent);
}

/// T20B: Python 导出器产出的固定小夹具必须与 Rust 编码器逐字节一致。
///
/// 训练侧 `tools/ranking/export_bidirectional.py` 与运行侧 `BidirectionalModel::encode`
/// 是同一个格式的两半。夹具由 `--self-test` 校验 JSON → 二进制;这里校验相反方向:
/// 解码成功、字段可读、重新编码与 Python 的字节完全相同。
#[test]
fn the_python_exported_fixture_decodes_and_re_encodes_byte_for_byte() {
    let fixture = include_bytes!("../../../tools/ranking/fixtures/tiny_bidirectional.bin");
    assert_eq!(&fixture[..4], &MODEL_MAGIC);
    assert_eq!(
        u32::from_le_bytes(fixture[4..8].try_into().unwrap()),
        MODEL_FORMAT_VERSION
    );

    let model = BidirectionalModel::decode(fixture).expect("Python fixture must decode");
    assert_eq!(
        model.encode(),
        fixture,
        "Rust encoder must match the Python exporter byte for byte"
    );
    assert_eq!(model.encoded_len(), fixture.len());
    assert!(model.vocabulary_len() > 0);
    assert!(model.feature_buckets() > 0);
    assert!(model.interaction_buckets() > 0);

    // 校验和覆盖完整正文,且重复往返不再变化。
    let body = &fixture[..fixture.len() - 8];
    let declared = u64::from_le_bytes(fixture[fixture.len() - 8..].try_into().unwrap());
    assert_eq!(fnv1a64(body), declared);
    assert_eq!(BidirectionalModel::decode(&model.encode()).unwrap(), model);

    // 夹具模型同样走真实评分路径:四段输入给出确定、可复现的 logit。
    let input = BidirectionalInput {
        left: "我们",
        input_raw: "kaihui",
        candidate: "开会",
        right: "吧",
        intent: EditIntent::Insert,
    };
    let first = model.score(&input);
    let second = BidirectionalModel::decode(fixture).unwrap().score(&input);
    assert_eq!(first.logit.to_bits(), second.logit.to_bits());
    assert!(first.logit.is_finite());
    assert!(first.intent_logits.iter().all(|value| value.is_finite()));
}
