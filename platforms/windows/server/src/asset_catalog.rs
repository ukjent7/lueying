//! 服务和 xtask 共用的发行资产表。
use serde::{Deserialize, Serialize};

/// 主词典:唯一的必需资产。
pub const ID_MAIN_DICT: &str = "main-dict-v4";
/// 搭配表。
pub const ID_COLLOCATION: &str = "collocation-v2";
/// 条件模型。
pub const ID_CONDITIONAL: &str = "conditional-v1";
/// 条件模型加速索引。
pub const ID_CONDITIONAL_INDEX: &str = "conditional-index-v1";
/// 一体化零停顿重排模型。
pub const ID_RERANK_UNIFIED: &str = "rerank-unified-v1";
/// 一体化决策头(过渡期)。
pub const ID_RERANK_HEAD: &str = "rerank-head-v1";
/// 一级训练排序模型。
pub const ID_RANK_FAST: &str = "rank-fast-v1";
/// 融合排序模型。
pub const ID_RANK_FUSION: &str = "rank-fusion-v1";
/// 双向/填空编辑判别模型(Phase 8)。
pub const ID_RERANK_BIDIRECTIONAL: &str = "rerank-bidirectional-v1";
/// 双向 Transformer 编码器(Stage M1):可选的替换候选,未通过门禁前只加载校验。
pub const ID_RERANK_BIDIRECTIONAL_TRANSFORMER: &str = "rerank-bidirectional-transformer-v1";
/// 意图/混合解码模型。
pub const ID_RANK_INTENT: &str = "rank-intent-v1";
/// 校准表。
pub const ID_RANK_CALIBRATION: &str = "rank-calibration-v1";

/// 资产的必需级别。决定缺失时是拒绝服务还是允许降级。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AssetRequirement {
    /// 缺了就不能提供该能力(主词典 → 应急词典)。
    Required,
    /// 缺了功能明显变弱,但仍可输入(搭配表、重排模型)。
    Recommended,
    /// 纯加速或额外信号,缺了只是少一层。
    Optional,
}

impl AssetRequirement {
    /// 稳定的无文本标签,清单 JSON 与诊断输出共用。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Required => "required",
            Self::Recommended => "recommended",
            Self::Optional => "optional",
        }
    }

    /// 从清单标签还原;未知标签返回 `None`,由调用方决定怎么处理。
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "required" => Some(Self::Required),
            "recommended" => Some(Self::Recommended),
            "optional" => Some(Self::Optional),
            _ => None,
        }
    }
}

/// 资产不可用时的允许降级行为。写进清单,升级前就能核对预期。
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DegradeBehavior {
    /// 没有回退:资产缺失即退出该能力(主词典 → 应急词典)。
    Refuse,
    /// 退回标量查询(条件模型索引 → LYCL 标量)。
    FallbackScalar,
    /// 退回确定性融合(训练排序模型缺失 → 确定性排序)。
    FallbackDeterministic,
}

impl DegradeBehavior {
    /// 稳定的无文本标签。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Refuse => "refuse",
            Self::FallbackScalar => "fallback_scalar",
            Self::FallbackDeterministic => "fallback_deterministic",
        }
    }

    /// 从清单标签还原。
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "refuse" => Some(Self::Refuse),
            "fallback_scalar" => Some(Self::FallbackScalar),
            "fallback_deterministic" => Some(Self::FallbackDeterministic),
            _ => None,
        }
    }
}

/// 生产资产清单必须覆盖的资产(逻辑 ID → 物理文件名 → 级别 → 降级行为)。
///
/// 新增资产先加在这里,清单校验会要求必需的条目确实存在。
pub const PRODUCTION_ASSETS: &[(&str, &str, AssetRequirement, DegradeBehavior)] = &[
    (
        ID_MAIN_DICT,
        "main.pyd4",
        AssetRequirement::Required,
        DegradeBehavior::Refuse,
    ),
    (
        ID_COLLOCATION,
        "collocation.bin",
        AssetRequirement::Recommended,
        DegradeBehavior::FallbackDeterministic,
    ),
    (
        ID_CONDITIONAL,
        "conditional.bin",
        AssetRequirement::Optional,
        DegradeBehavior::FallbackScalar,
    ),
    (
        ID_CONDITIONAL_INDEX,
        "conditional.lyci",
        AssetRequirement::Optional,
        DegradeBehavior::FallbackScalar,
    ),
    (
        ID_RERANK_UNIFIED,
        "rerank-unified.safetensors",
        AssetRequirement::Recommended,
        DegradeBehavior::FallbackDeterministic,
    ),
    (
        ID_RERANK_HEAD,
        "rerank-head.safetensors",
        AssetRequirement::Optional,
        DegradeBehavior::FallbackDeterministic,
    ),
    (
        ID_RANK_FAST,
        "rank-fast-v1.bin",
        AssetRequirement::Optional,
        DegradeBehavior::FallbackDeterministic,
    ),
    (
        ID_RANK_FUSION,
        "rank-fusion-v1.bin",
        AssetRequirement::Optional,
        DegradeBehavior::FallbackDeterministic,
    ),
    // 双向/填空模型:可选资产。缺失或损坏时保持现网 AR 评分(NeuralScorer),
    // 排序逐位不变;T20B 的离线评测门禁达标后才切生产评分器。
    (
        ID_RERANK_BIDIRECTIONAL,
        "rerank-bidirectional-v1.bin",
        AssetRequirement::Optional,
        DegradeBehavior::FallbackDeterministic,
    ),
    // Stage M1 的双向 Transformer 编码器:与上一项同一套能力,不同格式。可选资产,
    // 缺失或损坏时继续用现网 AR(NeuralScorer),排序逐位不变。
    (
        ID_RERANK_BIDIRECTIONAL_TRANSFORMER,
        "rerank-bidirectional-v1.safetensors",
        AssetRequirement::Optional,
        DegradeBehavior::FallbackDeterministic,
    ),
    (
        ID_RANK_INTENT,
        "rank-intent-v1.bin",
        AssetRequirement::Optional,
        DegradeBehavior::FallbackDeterministic,
    ),
    (
        ID_RANK_CALIBRATION,
        "rank-calibration-v1.bin",
        AssetRequirement::Optional,
        DegradeBehavior::FallbackScalar,
    ),
];

/// V1 发布代资产。它们独立于 Legacy 清单，由 xtask 在显式 opt-in 时校验并装入。
pub const V1_RELEASE_ASSETS: &[&str] =
    &["manifest.json", "manifest.sig", "base.lyb", "language.lym"];
