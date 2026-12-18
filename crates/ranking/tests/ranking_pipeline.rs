//! 两级排序的公共 API 集成门禁。
//!
//! 这些测试只使用 `lueying-ranking` 的公开接口,覆盖:
//!
//! * 版本化特征表与饱和个人收益;
//! * Python 导出夹具与 Rust 编码器逐字节一致;
//! * 无模型时基础分回退与人工置顶保护;
//! * 融合模型只在完整批次上应用,缺失/超时/部分批次整体回退。

use lueying_ranking::{
    CalibrationPoint, Calibrator, Candidate, CandidateId, CandidatePool, CompletionStatus,
    DecisionTree, FAST_FEATURE_COUNT, FEATURE_SCHEMA_VERSION, FUSION_FEATURE_COUNT,
    FastFeatureInput, FastRankRequest, FastRanker, Feature, FeatureVector, FrameIdentity,
    FusionDecision, FusionEvidence, FusionFeatureInput, FusionRequest, InputCoverage,
    LongTermEvidence, MAX_FEATURES, ModelEvidence, PersonalEvidence, Placement, PoolRevision,
    PublishPolicy, PublishRequest, RankFusion, ScoreBatch, Source, TreeEnsemble, TreeNode,
    extract_fast_features, extract_fusion_features, personal_local_gain, publish,
    saturated_local_gain,
};

fn candidate(text: &str, score: f64) -> Candidate {
    let mut candidate = Candidate::new(text, Source::Dictionary);
    candidate.coverage = InputCoverage::whole(text.len(), text.len(), 1);
    candidate.legacy_score = score;
    candidate
}

fn frame(pool: &CandidatePool) -> FrameIdentity {
    FrameIdentity::new(pool.revision(), 11, 2, 7)
}

fn confidence(value: f32) -> ModelEvidence {
    ModelEvidence {
        confidence: Some(value),
        ..ModelEvidence::default()
    }
}

fn batch(
    frame_identity: FrameIdentity,
    scores: Vec<(CandidateId, ModelEvidence)>,
    completion_status: CompletionStatus,
) -> ScoreBatch {
    ScoreBatch {
        frame_identity,
        model_revision: 21,
        scores,
        completion_status,
    }
}

fn neural_model(feature: u16, threshold: f32) -> TreeEnsemble {
    TreeEnsemble::from_trees(
        vec![DecisionTree::new(vec![
            TreeNode::internal(feature, threshold, true, 1, 2),
            TreeNode::leaf(-1.0),
            TreeNode::leaf(1.0),
        ])],
        1,
        128,
    )
    .expect("small neural model")
}

#[test]
fn feature_table_and_personal_gain_are_public_and_versioned() {
    assert_eq!(FEATURE_SCHEMA_VERSION, 3);
    assert_eq!(MAX_FEATURES, 148);
    assert_eq!(FAST_FEATURE_COUNT + FUSION_FEATURE_COUNT, MAX_FEATURES);
    assert_eq!(Feature::ALL.len(), MAX_FEATURES);
    assert_eq!(Feature::CoverageWhole.index(), 0);
    assert_eq!(Feature::BaseScore.index(), 98);
    assert_eq!(Feature::FusionNeuralProbability.index(), 100);
    assert_eq!(Feature::FusionNeuralMemoryMissing.index(), 127);
    assert_eq!(Feature::FusionBidirectionalLogit.index(), 128);
    assert_eq!(Feature::FusionBidirectionalGain.index(), 131);
    assert_eq!(Feature::FusionBidirectionalScored.index(), 132);
    assert_eq!(Feature::FusionCandidateCharLen.index(), MAX_FEATURES - 1);

    let personal = PersonalEvidence {
        component_gain: 1.5,
        transition_gain: 0.5,
        raw_memory_gain: 1.0,
        recent_pick_gain: 0.0,
        legacy_gain: 99.0,
        structured_assembled: true,
        whole_confirmations: 2,
        ..PersonalEvidence::default()
    };
    let expected = saturated_local_gain(3.0).unwrap();
    assert_eq!(personal_local_gain(&personal), Some(expected));

    let context = lueying_ranking::SurroundingContext::default();
    let mut candidate = candidate("你好", 1.0);
    candidate.personal = personal;
    let features = extract_fast_features(&FastFeatureInput::new(&candidate, &context));
    assert_eq!(
        features.get(Feature::PersonalLocalGainSaturated),
        Some(expected as f32)
    );
    assert_eq!(features.get(Feature::PersonalLegacyGain), None);
    assert_eq!(
        features.get(Feature::PersonalWholeConfirmations),
        Some(2.0f64.ln_1p() as f32)
    );
}

#[test]
fn python_fixture_round_trips_through_the_public_encoder() {
    let fixture = include_bytes!("../../../tools/ranking/fixtures/tiny_gbdt.bin");
    let ensemble = TreeEnsemble::decode(fixture).expect("decode fixture");
    assert_eq!(ensemble.encode().expect("encode fixture"), fixture);
    assert_eq!(ensemble.feature_schema_version(), 2);
    assert_eq!(ensemble.feature_count(), 132);
    assert_eq!(ensemble.max_depth(), 2);

    let mut intent_only = FeatureVector::new();
    intent_only.set_bool(Feature::IntentChinese, true);
    assert_eq!(ensemble.score(&intent_only).unwrap(), -0.25);
    let mut probability_only = FeatureVector::new();
    probability_only.set(Feature::FusionNeuralProbability, Some(0.1));
    assert_eq!(ensemble.score(&probability_only).unwrap(), -0.375);
    let mut both = intent_only;
    both.set(Feature::FusionNeuralProbability, Some(0.1));
    assert_eq!(ensemble.score(&both).unwrap(), 1.375);
}

#[test]
fn existing_schema_v2_asset_still_decodes_and_scores() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../data/rank-fusion-v1.bin");
    let bytes = std::fs::read(path).expect("data/rank-fusion-v1.bin 必须可读");
    let ensemble = TreeEnsemble::decode(&bytes).expect("data/rank-fusion-v1.bin 必须可解码");
    let schema = ensemble.feature_schema_version();
    assert!(
        schema == 2 || schema == 3,
        "unexpected schema version {schema}"
    );
    assert!(ensemble.feature_count() <= 148);
    assert_eq!(ensemble.score_mode(), lueying_ranking::ScoreMode::Residual);
    // 新运行时提取的是 Schema v3 向量;旧模型在 0..132 上必须继续可评分。
    let features = FeatureVector::new();
    let score = ensemble.score(&features).expect("旧资产必须能用新向量打分");
    assert!(score.is_finite());
}

#[test]
fn baseline_ranking_is_deterministic_and_pinned_stays_first() {
    let mut pinned = candidate("置顶", 0.0);
    pinned.placement = Placement::Pinned;
    let pool = CandidatePool::with_candidates(
        PoolRevision(4),
        [candidate("低分", 1.0), candidate("高分", 3.0), pinned],
    );
    let context = lueying_ranking::SurroundingContext::default();
    let ranker = FastRanker::baseline();
    let request = FastRankRequest::new(&pool, &context);
    let first = ranker.rank(request);
    let second = ranker.rank(request);
    assert_eq!(first, second);
    assert_eq!(
        first.iter().map(|ranked| ranked.id).collect::<Vec<_>>(),
        [CandidateId(2), CandidateId(1), CandidateId(0)]
    );
    assert_eq!(first[1].score, 3.0);
    assert_eq!(first[2].score, 1.0);

    let publication = publish(PublishRequest {
        pool: &pool,
        ranked: &first,
        page_size: 3,
        policy: &PublishPolicy::default(),
    });
    assert_eq!(publication.ids[0], CandidateId(2));
}

#[test]
fn fusion_requires_a_complete_batch_and_falls_back_cleanly() {
    let pool = CandidatePool::with_candidates(
        PoolRevision(9),
        [candidate("低", 1.0), candidate("高", 2.0)],
    );
    let context = lueying_ranking::SurroundingContext::default();
    let frame_identity = frame(&pool);
    let fusion = RankFusion::with_model(
        FastRanker::baseline(),
        neural_model(100, 0.5),
        Calibrator::identity(),
    )
    .unwrap();

    let complete = batch(
        frame_identity,
        vec![
            (CandidateId(0), confidence(0.9)),
            (CandidateId(1), confidence(0.1)),
        ],
        CompletionStatus::Complete,
    );
    let applied = fusion.rank(FusionRequest::new(
        &pool,
        &context,
        frame_identity,
        Some(&complete),
    ));
    assert_eq!(applied.decision, FusionDecision::Applied);
    assert_eq!(applied.ranked[0].id, CandidateId(0));

    let partial = batch(
        frame_identity,
        vec![(CandidateId(0), confidence(0.9))],
        CompletionStatus::PartialBudget,
    );
    let fallback = fusion.rank(FusionRequest::new(
        &pool,
        &context,
        frame_identity,
        Some(&partial),
    ));
    assert_eq!(
        fallback.decision,
        FusionDecision::FallbackBatchIncomplete(CompletionStatus::PartialBudget)
    );
    assert_eq!(fallback.ranked[0].id, CandidateId(1));
    assert_eq!(fallback.ranked[0].score, 2.0);

    let no_batch = fusion.rank(FusionRequest::new(&pool, &context, frame_identity, None));
    assert_eq!(no_batch.decision, FusionDecision::FallbackNoBatch);
    assert_eq!(no_batch.ranked[0].id, CandidateId(1));

    let no_model = RankFusion::baseline().rank(FusionRequest::new(
        &pool,
        &context,
        frame_identity,
        Some(&complete),
    ));
    assert_eq!(no_model.decision, FusionDecision::FallbackNoModel);
    assert_eq!(no_model.ranked[0].id, CandidateId(1));
}

#[test]
fn fusion_features_distinguish_missing_from_real_zero() {
    let candidate = candidate("你好", 1.0);
    let context = lueying_ranking::SurroundingContext::default();
    let fast = FastFeatureInput::new(&candidate, &context);
    let missing = extract_fusion_features(&FusionFeatureInput::new(fast));
    assert!(!missing.is_present(Feature::FusionNeuralProbability));
    assert_eq!(missing.get(Feature::FusionNeuralEvidenceMissing), Some(1.0));
    assert_eq!(missing.get(Feature::FusionLongTermMissing), Some(1.0));

    let neural = FusionEvidence {
        neural_available: true,
        neural_probability: Some(0.0),
        calibrated_confidence: Some(0.0),
        ..FusionEvidence::default()
    };
    let present = extract_fusion_features(
        &FusionFeatureInput::new(fast)
            .with_neural(neural)
            .with_long_term(LongTermEvidence::from_personal(&candidate.personal, true)),
    );
    assert_eq!(present.get(Feature::FusionNeuralProbability), Some(0.0));
    assert_eq!(present.get(Feature::FusionCalibratedConfidence), Some(0.0));
    assert_eq!(present.get(Feature::FusionNeuralEvidenceMissing), Some(0.0));
    assert_eq!(present.get(Feature::FusionLongTermMissing), Some(0.0));
}

#[test]
fn calibration_asset_round_trips_and_clamps() {
    let calibrator = Calibrator::platt(1.5, -0.5)
        .unwrap()
        .with_isotonic([
            CalibrationPoint::new(0.0, 0.0),
            CalibrationPoint::new(1.0, 1.0),
        ])
        .unwrap();
    let decoded = Calibrator::decode_text(&calibrator.encode_text()).unwrap();
    assert_eq!(decoded, calibrator);
    for probability in [-1.0, 0.0, 0.1, 0.5, 0.9, 1.0, 2.0, f32::NAN] {
        let output = decoded.calibrate_probability(probability);
        assert!(output.is_finite());
        assert!((0.0..=1.0).contains(&output));
    }
}
