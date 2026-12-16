//! 正式生产资产清单、完整校验与统一降级矩阵。
//!
//! 发布包与可执行文件同目录放一份 `assets-manifest.json`。启动时按它校验
//! 每个资产的字节长度与 SHA-256,给出 `verified / degraded / corrupt / missing`
//! 四种无文本状态;旧发布包没有这份清单时记录 `missing`,运行时完全按既有的
//! 逐文件探测路径工作,行为不变。
//!
//! 这里只有与平台无关的纯逻辑:路径安全、清单结构、摘要校验与降级映射。
//! Linux 单测与 Windows 常驻服务共用同一份实现,避免两套判断漂移。
//!
//! 两条独立的可用性维度:
//! - 公共资产 [`ProductionDegradeLevel`]:主词典、搭配表、条件模型、神经重排。
//! - 个人记忆 [`MemoryAvailability`]:只由个人词库/长期记忆存储自身决定。
//!
//! 公共模型或主词典故障时个人记忆仍独立可用,不允许连坐失效。

use std::cmp::Ordering;
use std::collections::HashSet;
use std::path::Path;

use lueying_ext::manifest::sha256::sha256_reader;
use lueying_ranking::features::FEATURE_SCHEMA_VERSION;
use serde::{Deserialize, Serialize};

/// 正式资产清单文件名(与可执行文件同目录)。
pub const MANIFEST_FILE: &str = "assets-manifest.json";
/// 旧发布包里的体积清单;新清单保留它只为兼容既有安装与冒烟脚本。
pub const LEGACY_MANIFEST_FILE: &str = "manifest.json";
/// 当前清单结构版本。
pub const MANIFEST_SCHEMA_VERSION: u32 = 1;
/// 清单只放元数据,超过这个大小说明放错了东西。
pub const MAX_MANIFEST_BYTES: u64 = 64 * 1024;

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

/// 单个资产的校验结果。只描述文件本身,不含任何用户文本。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AssetFileStatus {
    /// 存在,长度与 SHA-256 都符合清单。
    Verified,
    /// 文件不存在。
    Missing,
    /// 存在但长度或摘要不符(被截断、篡改或换成了别的版本)。
    Corrupt,
    /// 文件本身可能完好,但声明的特征表版本与运行时不一致。
    SchemaMismatch,
}

impl AssetFileStatus {
    /// 稳定的无文本标签。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Verified => "verified",
            Self::Missing => "missing",
            Self::Corrupt => "corrupt",
            Self::SchemaMismatch => "schema_mismatch",
        }
    }

    /// 是否按清单完整可用。
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Verified)
    }
}

/// 清单里的一条资产:逻辑 ID 与物理文件名在这里解耦。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetEntry {
    /// 逻辑 ID(跨版本稳定),例如 `main-dict-v4`。
    pub id: String,
    /// 物理文件名,必须是与清单同目录的平坦文件名。
    pub path: String,
    /// 必需级别。
    pub requirement: AssetRequirement,
    /// 缺失时允许的降级行为。
    pub degrade: DegradeBehavior,
    /// 字节长度。
    pub bytes: u64,
    /// 64 位小写十六进制 SHA-256。
    pub sha256: String,
    /// 模型自带的特征表版本;非模型资产为 `None`。
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feature_schema: Option<u32>,
}

/// 正式资产清单:版本门控 + 资产表。
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetManifest {
    /// 清单结构版本,当前为 [`MANIFEST_SCHEMA_VERSION`]。
    pub schema_version: u32,
    /// 能读懂这份清单的最小运行时版本。
    pub min_runtime_version: String,
    /// 构建这些模型时使用的特征表版本。
    pub feature_schema: u32,
    /// 主词典词表版本。
    pub vocab_version: String,
    /// 模型兼容组:不同组的模型不能混装。
    pub compat_group: String,
    /// 资产表。
    pub assets: Vec<AssetEntry>,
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

/// 生产资产清单的必需条目(逻辑 ID 列表)。
fn required_ids() -> impl Iterator<Item = &'static str> {
    PRODUCTION_ASSETS
        .iter()
        .filter(|(_, _, requirement, _)| *requirement == AssetRequirement::Required)
        .map(|(id, _, _, _)| *id)
}

/// 清单结构或校验错误。全部是不含用户文本的固定描述。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ManifestError {
    /// 清单结构版本不受支持。
    Schema {
        /// 清单声明的版本。
        found: u32,
        /// 本运行时支持的版本。
        supported: u32,
    },
    /// 特征表版本与运行时不一致。
    FeatureSchema {
        /// 清单声明的版本。
        found: u32,
        /// 运行时支持的版本。
        supported: u32,
    },
    /// 版本号写得不成形。
    InvalidVersion {
        /// 出问题的字段名。
        field: &'static str,
        /// 字段内容。
        text: String,
    },
    /// 清单要求更新的运行时。
    RuntimeTooOld {
        /// 清单要求的最低版本。
        required: String,
        /// 当前运行时版本。
        current: String,
    },
    /// 资产表为空。
    EmptyAssets,
    /// 逻辑 ID 为空。
    EmptyId,
    /// 重复的逻辑 ID。
    DuplicateId(String),
    /// 重复的物理文件名。
    DuplicatePath(String),
    /// 路径不安全(空、绝对、含分隔符、`..` 穿越或非法字符)。
    UnsafePath {
        /// 出问题的逻辑 ID。
        id: String,
        /// 出问题的路径。
        path: String,
    },
    /// SHA-256 不是 64 位小写十六进制。
    InvalidSha256(String),
    /// 字节长度为 0。
    InvalidLength(String),
    /// 清单没有声明必需的资产。
    MissingRequiredAsset(String),
    /// 必需资产存在但不可用。
    RequiredAssetBad {
        /// 逻辑 ID。
        id: String,
        /// 校验状态标签。
        status: &'static str,
    },
    /// 读清单失败。
    Io(String),
    /// 清单 JSON 解析失败。
    Parse(String),
}

impl std::fmt::Display for ManifestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Schema { found, supported } => {
                write!(f, "资产清单结构版本 {found} 不受支持(需要 {supported})")
            }
            Self::FeatureSchema { found, supported } => {
                write!(f, "资产清单特征表版本 {found} 与运行时 {supported} 不一致")
            }
            Self::InvalidVersion { field, text } => {
                write!(f, "资产清单字段 {field} 的版本号无效: {text}")
            }
            Self::RuntimeTooOld { required, current } => {
                write!(f, "资产清单要求运行时 {required},当前 {current}")
            }
            Self::EmptyAssets => write!(f, "资产清单没有任何资产"),
            Self::EmptyId => write!(f, "资产清单有空的逻辑 ID"),
            Self::DuplicateId(id) => write!(f, "资产清单重复的逻辑 ID: {id}"),
            Self::DuplicatePath(path) => write!(f, "资产清单重复的物理文件名: {path}"),
            Self::UnsafePath { id, path } => {
                write!(f, "资产清单路径不安全: {id} → {path}")
            }
            Self::InvalidSha256(id) => write!(f, "资产 {id} 的 SHA-256 不是 64 位小写十六进制"),
            Self::InvalidLength(id) => write!(f, "资产 {id} 的字节长度为 0"),
            Self::MissingRequiredAsset(id) => write!(f, "资产清单缺少必需资产: {id}"),
            Self::RequiredAssetBad { id, status } => {
                write!(f, "必需资产 {id} 不可用: {status}")
            }
            Self::Io(message) => write!(f, "读取资产清单失败: {message}"),
            Self::Parse(message) => write!(f, "解析资产清单失败: {message}"),
        }
    }
}

impl std::error::Error for ManifestError {}

/// 一条资产的校验结果(带清单里的级别与降级行为)。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssetCheck {
    /// 逻辑 ID。
    pub id: String,
    /// 物理文件名。
    pub path: String,
    /// 必需级别。
    pub requirement: AssetRequirement,
    /// 允许的降级行为。
    pub degrade: DegradeBehavior,
    /// 校验状态。
    pub status: AssetFileStatus,
}

/// 整份清单的校验结论。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ManifestStatus {
    /// 同目录没有 `assets-manifest.json`(旧发布包)。
    #[default]
    Missing,
    /// 清单内全部资产通过。
    Verified,
    /// 清单可读,只有非必需资产缺失或损坏。
    Degraded,
    /// 清单读不懂、结构非法或必需资产不可用。
    Corrupt,
}

impl ManifestStatus {
    /// 稳定的无文本标签。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Missing => "missing",
            Self::Verified => "verified",
            Self::Degraded => "degraded",
            Self::Corrupt => "corrupt",
        }
    }

    /// 清单是否存在(旧发布包为 `false`)。
    pub const fn is_present(self) -> bool {
        !matches!(self, Self::Missing)
    }

    /// 是否全部资产通过。
    pub const fn is_verified(self) -> bool {
        matches!(self, Self::Verified)
    }
}

/// 一次 `verify_dir` 的结果:逐资产状态 + 汇总结论。
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifyReport {
    checks: Vec<AssetCheck>,
}

impl VerifyReport {
    fn new(checks: Vec<AssetCheck>) -> Self {
        Self { checks }
    }

    /// 逐资产结果,顺序与清单一致。
    pub fn checks(&self) -> &[AssetCheck] {
        &self.checks
    }

    /// 某个逻辑 ID 的校验状态;清单没声明时为 `None`。
    pub fn status(&self, id: &str) -> Option<AssetFileStatus> {
        self.checks
            .iter()
            .find(|check| check.id == id)
            .map(|check| check.status)
    }

    /// 某个逻辑 ID 是否按清单完整可用;未声明同样算不可用。
    pub fn is_verified(&self, id: &str) -> bool {
        self.status(id).is_some_and(AssetFileStatus::is_verified)
    }

    /// 汇总结论:只允许非必需资产出问题时为 `Degraded`。
    pub fn level(&self) -> ManifestStatus {
        let mut degraded = false;
        for check in &self.checks {
            if check.status.is_verified() {
                continue;
            }
            if check.requirement == AssetRequirement::Required {
                return ManifestStatus::Corrupt;
            }
            degraded = true;
        }
        if degraded {
            ManifestStatus::Degraded
        } else {
            ManifestStatus::Verified
        }
    }
}

/// 启动时的一次性检查结果,直接用于协议上报。
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ManifestCheck {
    /// 汇总状态。
    pub status: ManifestStatus,
    /// 逐资产结果;清单缺失或读不懂时为空。
    pub checks: Vec<AssetCheck>,
}

impl ManifestCheck {
    /// 某个逻辑 ID 的校验状态;清单缺失时为 `None`。
    pub fn status_of(&self, id: &str) -> Option<AssetFileStatus> {
        self.checks
            .iter()
            .find(|check| check.id == id)
            .map(|check| check.status)
    }
}

/// 统一的五级生产降级状态。与蓝图 17.5 同名,跨平台只此一套标签。
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProductionDegradeLevel {
    /// 主词典、搭配表、条件模型、神经重排都在。
    Full,
    /// 神经重排不可用,其余正常。
    NoNeural,
    /// 条件模型/搭配表不可用,但神经重排仍在。
    NoConditional,
    /// 只剩主词典的确定性排序。
    DictionaryOnly,
    /// 主词典也不可用,用内置应急词典。
    Emergency,
}

impl ProductionDegradeLevel {
    /// 稳定的无文本标签。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Full => "full",
            Self::NoNeural => "no_neural",
            Self::NoConditional => "no_conditional",
            Self::DictionaryOnly => "dictionary_only",
            Self::Emergency => "emergency",
        }
    }

    /// 从标签还原。
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "full" => Some(Self::Full),
            "no_neural" => Some(Self::NoNeural),
            "no_conditional" => Some(Self::NoConditional),
            "dictionary_only" => Some(Self::DictionaryOnly),
            "emergency" => Some(Self::Emergency),
            _ => None,
        }
    }

    /// 由实际加载状态推出统一等级。
    ///
    /// `dict_source` 为 `builtin` 说明主词典缺失或损坏,直接 `Emergency`;
    /// 搭配表缺失时条件模型必然不可用,归入 `NoConditional`,不另设一级。
    pub fn from_availability(
        dict_source: &str,
        gram: bool,
        conditional_loaded: bool,
        rerank: bool,
    ) -> Self {
        if dict_source == "builtin" {
            Self::Emergency
        } else if !gram && !rerank {
            Self::DictionaryOnly
        } else if !rerank {
            Self::NoNeural
        } else if !gram || !conditional_loaded {
            Self::NoConditional
        } else {
            Self::Full
        }
    }
}

/// 个人词库与长期记忆的可用性。与公共资产降级彻底解耦。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MemoryAvailability {
    /// 可读可写。
    #[default]
    Available,
    /// 可读但写不进去(磁盘只读、权限或配额);个人记忆仍然有效。
    DegradedReadOnly,
    /// 完全不可用(目录无法建立或打不开)。
    Unavailable,
}

impl MemoryAvailability {
    /// 稳定的无文本标签。
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Available => "available",
            Self::DegradedReadOnly => "degraded_read_only",
            Self::Unavailable => "unavailable",
        }
    }

    /// 从标签还原。
    pub fn parse(label: &str) -> Option<Self> {
        match label {
            "available" => Some(Self::Available),
            "degraded_read_only" => Some(Self::DegradedReadOnly),
            "unavailable" => Some(Self::Unavailable),
            _ => None,
        }
    }
}

/// 个人记忆存储自身的状况。只有它决定 [`MemoryAvailability`]。
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PersonalMemoryStore {
    /// 可读可写。
    #[default]
    Writable,
    /// 只能读。
    ReadOnly,
    /// 目录打不开。
    Unavailable,
}

/// 个人记忆可用性:只看个人存储,公共资产状态不参与。
///
/// 签名刻意不接收 [`ProductionDegradeLevel`]:主词典或模型故障时个人词库
/// 与长期记忆仍独立可用,零连坐。
pub const fn memory_availability(store: PersonalMemoryStore) -> MemoryAvailability {
    match store {
        PersonalMemoryStore::Writable => MemoryAvailability::Available,
        PersonalMemoryStore::ReadOnly => MemoryAvailability::DegradedReadOnly,
        PersonalMemoryStore::Unavailable => MemoryAvailability::Unavailable,
    }
}

/// 平坦文件名的安全判定:拒绝空、绝对、分隔符、`..` 与非法字符。
///
/// 清单声明的资产只允许与清单位于同一目录,所以路径里不能出现任何目录
/// 含义;授权花字符时 Windows 与 Linux 的解释差异也被一并排除。
pub fn is_safe_asset_path(path: &str) -> bool {
    !path.is_empty()
        && path.len() <= 128
        && path != "."
        && !path.contains("..")
        && path
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '.' | '_' | '-'))
}

/// 小写十六进制 SHA-256。
fn is_lower_sha256(text: &str) -> bool {
    text.len() == 64
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// 点分数字版本;预发布后缀与构建元数据不参与比较。
fn version_parts(text: &str) -> Option<Vec<u64>> {
    let core = text.trim().split(['-', '+']).next()?;
    let mut parts = Vec::new();
    for piece in core.split('.') {
        if piece.is_empty() || !piece.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts.push(piece.parse::<u64>().ok()?);
    }
    (!parts.is_empty()).then_some(parts)
}

/// 补零比较两个版本段。
fn version_cmp(left: &[u64], right: &[u64]) -> Ordering {
    let len = left.len().max(right.len());
    for index in 0..len {
        let a = left.get(index).copied().unwrap_or(0);
        let b = right.get(index).copied().unwrap_or(0);
        match a.cmp(&b) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

impl AssetManifest {
    /// 解析清单 JSON。只解析结构与类型,不做文件校验。
    pub fn from_json(bytes: &[u8]) -> Result<Self, ManifestError> {
        serde_json::from_slice(bytes).map_err(|error| ManifestError::Parse(error.to_string()))
    }

    /// 序列化为清单 JSON。
    pub fn to_json(&self) -> Result<Vec<u8>, ManifestError> {
        serde_json::to_vec_pretty(self).map_err(|error| ManifestError::Parse(error.to_string()))
    }

    /// 结构校验:版本、路径安全、重复项、摘要格式与必需资产是否声明。
    pub fn validate(&self) -> Result<(), ManifestError> {
        if self.schema_version != MANIFEST_SCHEMA_VERSION {
            return Err(ManifestError::Schema {
                found: self.schema_version,
                supported: MANIFEST_SCHEMA_VERSION,
            });
        }
        if self.feature_schema != FEATURE_SCHEMA_VERSION {
            return Err(ManifestError::FeatureSchema {
                found: self.feature_schema,
                supported: FEATURE_SCHEMA_VERSION,
            });
        }
        if version_parts(&self.min_runtime_version).is_none() {
            return Err(ManifestError::InvalidVersion {
                field: "min_runtime_version",
                text: self.min_runtime_version.clone(),
            });
        }
        if self.assets.is_empty() {
            return Err(ManifestError::EmptyAssets);
        }
        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        for entry in &self.assets {
            if entry.id.is_empty() {
                return Err(ManifestError::EmptyId);
            }
            if !ids.insert(entry.id.as_str()) {
                return Err(ManifestError::DuplicateId(entry.id.clone()));
            }
            if !is_safe_asset_path(&entry.path) {
                return Err(ManifestError::UnsafePath {
                    id: entry.id.clone(),
                    path: entry.path.clone(),
                });
            }
            if !paths.insert(entry.path.as_str()) {
                return Err(ManifestError::DuplicatePath(entry.path.clone()));
            }
            if !is_lower_sha256(&entry.sha256) {
                return Err(ManifestError::InvalidSha256(entry.id.clone()));
            }
            if entry.bytes == 0 {
                return Err(ManifestError::InvalidLength(entry.id.clone()));
            }
        }
        for id in required_ids() {
            if !ids.contains(id) {
                return Err(ManifestError::MissingRequiredAsset(id.to_string()));
            }
        }
        Ok(())
    }

    /// 清单要求的最低运行时版本是否满足。预发布后缀不参与比较。
    pub fn check_runtime_version(&self, runtime_version: &str) -> Result<(), ManifestError> {
        let Some(required) = version_parts(&self.min_runtime_version) else {
            return Err(ManifestError::InvalidVersion {
                field: "min_runtime_version",
                text: self.min_runtime_version.clone(),
            });
        };
        let Some(current) = version_parts(runtime_version) else {
            return Err(ManifestError::InvalidVersion {
                field: "runtime_version",
                text: runtime_version.to_string(),
            });
        };
        if version_cmp(&current, &required) == Ordering::Less {
            return Err(ManifestError::RuntimeTooOld {
                required: self.min_runtime_version.clone(),
                current: runtime_version.to_string(),
            });
        }
        Ok(())
    }

    /// 校验清单与目录里的全部资产。
    ///
    /// 结构非法、运行时版本过旧或**必需**资产不可用时返回 `Err`(拒绝启动
    /// 该清单);非必需资产缺失或损坏只体现在逐资产状态与 `Degraded`。
    pub fn verify_dir(&self, dir: &Path) -> Result<VerifyReport, ManifestError> {
        self.validate()?;
        self.check_runtime_version(env!("CARGO_PKG_VERSION"))?;
        let mut checks = Vec::with_capacity(self.assets.len());
        for entry in &self.assets {
            checks.push(AssetCheck {
                id: entry.id.clone(),
                path: entry.path.clone(),
                requirement: entry.requirement,
                degrade: entry.degrade,
                status: file_status(self.feature_schema, dir, entry),
            });
        }
        let report = VerifyReport::new(checks);
        if let Some(bad) = report.checks.iter().find(|check| {
            check.requirement == AssetRequirement::Required && !check.status.is_verified()
        }) {
            return Err(ManifestError::RequiredAssetBad {
                id: bad.id.clone(),
                status: bad.status.as_str(),
            });
        }
        Ok(report)
    }
}

/// 单个资产的状态:先看文件,再看特征表版本。
fn file_status(manifest_schema: u32, dir: &Path, entry: &AssetEntry) -> AssetFileStatus {
    let path = dir.join(&entry.path);
    let Ok(metadata) = std::fs::metadata(&path) else {
        return AssetFileStatus::Missing;
    };
    if !metadata.is_file() {
        return AssetFileStatus::Missing;
    }
    if entry
        .feature_schema
        .is_some_and(|schema| schema != manifest_schema)
    {
        return AssetFileStatus::SchemaMismatch;
    }
    if metadata.len() != entry.bytes {
        return AssetFileStatus::Corrupt;
    }
    let Ok(file) = std::fs::File::open(&path) else {
        return AssetFileStatus::Corrupt;
    };
    match sha256_reader(file) {
        Ok(digest) if digest == entry.sha256 => AssetFileStatus::Verified,
        Ok(_) | Err(_) => AssetFileStatus::Corrupt,
    }
}

/// 检查目录里的 `assets-manifest.json`;没有清单时返回 `Missing`。
///
/// 只读取清单与资产状态,不加载模型、不碰用户数据。
pub fn check_dir(dir: &Path) -> ManifestCheck {
    let path = dir.join(MANIFEST_FILE);
    let Ok(metadata) = std::fs::metadata(&path) else {
        return ManifestCheck::default();
    };
    if !metadata.is_file() || metadata.len() > MAX_MANIFEST_BYTES {
        return ManifestCheck {
            status: ManifestStatus::Corrupt,
            checks: Vec::new(),
        };
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(_) => {
            return ManifestCheck {
                status: ManifestStatus::Corrupt,
                checks: Vec::new(),
            };
        }
    };
    let manifest = match AssetManifest::from_json(&bytes) {
        Ok(manifest) => manifest,
        Err(_) => {
            return ManifestCheck {
                status: ManifestStatus::Corrupt,
                checks: Vec::new(),
            };
        }
    };
    match manifest.verify_dir(dir) {
        Ok(report) => ManifestCheck {
            status: report.level(),
            checks: report.checks().to_vec(),
        },
        Err(_) => ManifestCheck {
            status: ManifestStatus::Corrupt,
            checks: Vec::new(),
        },
    }
}

/// 同目录没有清单时按旧发布包处理:返回 `Missing`,探测路径不变。
pub fn check_exe_dir() -> ManifestCheck {
    let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(Path::to_path_buf))
    else {
        return ManifestCheck::default();
    };
    check_dir(&dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(tag: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "lueying-assets-{tag}-{}-{:?}",
            std::process::id(),
            std::thread::current().id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn digest(bytes: &[u8]) -> String {
        sha256_reader(bytes).unwrap()
    }

    fn entry(
        id: &str,
        path: &str,
        requirement: AssetRequirement,
        bytes: &[u8],
        feature_schema: Option<u32>,
    ) -> AssetEntry {
        AssetEntry {
            id: id.to_string(),
            path: path.to_string(),
            requirement,
            degrade: DegradeBehavior::FallbackDeterministic,
            bytes: bytes.len() as u64,
            sha256: digest(bytes),
            feature_schema,
        }
    }

    fn manifest(assets: Vec<AssetEntry>) -> AssetManifest {
        AssetManifest {
            schema_version: MANIFEST_SCHEMA_VERSION,
            min_runtime_version: "0.1.0".to_string(),
            feature_schema: FEATURE_SCHEMA_VERSION,
            vocab_version: "2026.03".to_string(),
            compat_group: "unified-v1".to_string(),
            assets,
        }
    }

    fn write(dir: &Path, name: &str, bytes: &[u8]) {
        std::fs::write(dir.join(name), bytes).unwrap();
    }

    /// 完整的一套生产资产:主词典 + 搭配表 + 条件模型 + 索引 + 重排模型。
    fn full_assets(dir: &Path) -> AssetManifest {
        let dict = b"main-dict-bytes";
        let collocation = collocation_bytes();
        let conditional = conditional_bytes();
        let rerank = b"rerank-unified-bytes";
        write(dir, "main.pyd4", dict);
        write(dir, "collocation.bin", &collocation);
        write(dir, "conditional.bin", &conditional);
        write(dir, "rerank-unified.safetensors", rerank);
        // 索引必须与条件模型配套,不能随手写几个字节冒充。
        let index = {
            let gram = lueying_dict::gram::Gram::open(&dir.join("collocation.bin"))
                .expect("open collocation");
            let model = gram.conditional().expect("conditional");
            lueying_dict::conditional::index::build(model)
                .expect("build index")
                .0
        };
        write(dir, "conditional.lyci", &index);
        manifest(vec![
            entry(
                ID_MAIN_DICT,
                "main.pyd4",
                AssetRequirement::Required,
                dict,
                None,
            ),
            entry(
                ID_COLLOCATION,
                "collocation.bin",
                AssetRequirement::Recommended,
                &collocation,
                None,
            ),
            entry(
                ID_CONDITIONAL,
                "conditional.bin",
                AssetRequirement::Optional,
                &conditional,
                None,
            ),
            entry(
                ID_CONDITIONAL_INDEX,
                "conditional.lyci",
                AssetRequirement::Optional,
                &index,
                None,
            ),
            entry(
                ID_RERANK_UNIFIED,
                "rerank-unified.safetensors",
                AssetRequirement::Recommended,
                rerank,
                None,
            ),
        ])
    }

    fn collocation_bytes() -> Vec<u8> {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(b"LYCL");
        bytes.extend_from_slice(&2u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes
    }

    fn conditional_bytes() -> Vec<u8> {
        use lueying_dict::conditional::{MAGIC, SLOT, char_key, checksum, slot};
        let key = char_key(&['一' as u16]);
        let slots = 9;
        let mut body = vec![0u8; slots * SLOT];
        let mut at = slot(key, slots);
        while body[at * SLOT..at * SLOT + 8] != [0; 8] {
            at = (at + 1) % slots;
        }
        body[at * SLOT..at * SLOT + 8].copy_from_slice(&key.to_le_bytes());
        body[at * SLOT + 8..at * SLOT + 10].copy_from_slice(&100i16.to_le_bytes());
        body[at * SLOT + 10..at * SLOT + 12].copy_from_slice(&0i16.to_le_bytes());
        let mut bytes = Vec::with_capacity(24 + body.len());
        bytes.extend_from_slice(MAGIC);
        bytes.extend_from_slice(&(slots as u64).to_le_bytes());
        bytes.extend_from_slice(&checksum(&body).to_le_bytes());
        bytes.extend_from_slice(&body);
        bytes
    }

    /// 五种生产降级组合都要落到统一标签。
    #[test]
    fn all_five_degrade_levels_are_reachable() {
        let cases = [
            ("pyd4", true, true, true, ProductionDegradeLevel::Full),
            ("pyd4", true, true, false, ProductionDegradeLevel::NoNeural),
            (
                "pyd4",
                true,
                false,
                true,
                ProductionDegradeLevel::NoConditional,
            ),
            (
                "pyd4",
                false,
                true,
                true,
                ProductionDegradeLevel::NoConditional,
            ),
            (
                "pyd4",
                false,
                false,
                false,
                ProductionDegradeLevel::DictionaryOnly,
            ),
            (
                "builtin",
                true,
                true,
                true,
                ProductionDegradeLevel::Emergency,
            ),
            (
                "tsv",
                false,
                false,
                true,
                ProductionDegradeLevel::NoConditional,
            ),
        ];
        for (dict, gram, conditional, rerank, expected) in cases {
            assert_eq!(
                ProductionDegradeLevel::from_availability(dict, gram, conditional, rerank),
                expected,
                "dict={dict} gram={gram} conditional={conditional} rerank={rerank}"
            );
        }
        for level in [
            ProductionDegradeLevel::Full,
            ProductionDegradeLevel::NoNeural,
            ProductionDegradeLevel::NoConditional,
            ProductionDegradeLevel::DictionaryOnly,
            ProductionDegradeLevel::Emergency,
        ] {
            assert_eq!(ProductionDegradeLevel::parse(level.as_str()), Some(level));
        }
        assert_eq!(ProductionDegradeLevel::parse("no_gram"), None);
    }

    /// 条件模型正常、索引缺失或损坏时,条件模型仍算可用,索引独立报告。
    #[test]
    fn conditional_model_loads_while_index_reports_independently() {
        use lueying_dict::gram::Gram;

        let dir = temp_dir("conditional");
        let manifest = full_assets(&dir);

        let report = manifest.verify_dir(&dir).expect("全部资产通过");
        assert_eq!(report.level(), ManifestStatus::Verified);
        assert_eq!(
            report.status(ID_CONDITIONAL),
            Some(AssetFileStatus::Verified)
        );
        assert_eq!(
            report.status(ID_CONDITIONAL_INDEX),
            Some(AssetFileStatus::Verified)
        );
        // 清单通过时 Gram 侧同样是 loaded/loaded。
        let gram = Gram::open(&dir.join("collocation.bin")).expect("open collocation");
        assert_eq!(gram.conditional_status().as_str(), "loaded");
        assert_eq!(gram.conditional_index_status().as_str(), "loaded");

        // 索引缺失:条件模型仍加载,清单整体降级。
        std::fs::remove_file(dir.join("conditional.lyci")).unwrap();
        let report = manifest.verify_dir(&dir).expect("可选资产缺失不算拒绝");
        assert_eq!(report.level(), ManifestStatus::Degraded);
        assert_eq!(
            report.status(ID_CONDITIONAL),
            Some(AssetFileStatus::Verified)
        );
        assert_eq!(
            report.status(ID_CONDITIONAL_INDEX),
            Some(AssetFileStatus::Missing)
        );
        let gram = Gram::open(&dir.join("collocation.bin")).expect("open collocation");
        assert_eq!(gram.conditional_status().as_str(), "loaded");
        assert_eq!(gram.conditional_index_status().as_str(), "missing");
        assert!(!gram.has_conditional_index());

        // 索引被换成垃圾字节:条件模型仍加载,清单与 Gram 都报 corrupt。
        write(&dir, "conditional.lyci", b"LYCI\x01\x05\x00\x00");
        let report = manifest.verify_dir(&dir).expect("可选资产损坏不算拒绝");
        assert_eq!(report.level(), ManifestStatus::Degraded);
        assert_eq!(
            report.status(ID_CONDITIONAL_INDEX),
            Some(AssetFileStatus::Corrupt)
        );
        let gram = Gram::open(&dir.join("collocation.bin")).expect("open collocation");
        assert_eq!(gram.conditional_status().as_str(), "loaded");
        assert_eq!(gram.conditional_index_status().as_str(), "corrupt");
        assert!(!gram.has_conditional_index());

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 训练排序模型缺失、损坏或特征表不匹配时只降级,清单与加载器都不 panic。
    #[test]
    fn rank_models_degrade_without_failing_the_catalog() {
        use lueying_ranking::fast_rank::TreeEnsemble;

        let dir = temp_dir("rank-models");
        let fast = vec![0u8; 32];
        let fusion = vec![1u8; 64];
        write(&dir, "main.pyd4", b"main-dict-bytes");
        let catalog = manifest(vec![
            entry(
                ID_MAIN_DICT,
                "main.pyd4",
                AssetRequirement::Required,
                b"main-dict-bytes",
                None,
            ),
            entry(
                ID_RANK_FAST,
                "rank-fast-v1.bin",
                AssetRequirement::Optional,
                &fast,
                Some(FEATURE_SCHEMA_VERSION),
            ),
            entry(
                ID_RANK_FUSION,
                "rank-fusion-v1.bin",
                AssetRequirement::Optional,
                &fusion,
                Some(FEATURE_SCHEMA_VERSION),
            ),
        ]);

        // 两个可选模型都缺失:清单只降级。
        let report = catalog.verify_dir(&dir).expect("可选模型缺失");
        assert_eq!(report.level(), ManifestStatus::Degraded);
        assert_eq!(report.status(ID_RANK_FAST), Some(AssetFileStatus::Missing));
        assert_eq!(
            report.status(ID_RANK_FUSION),
            Some(AssetFileStatus::Missing)
        );

        // 写入完整字节:通过。
        write(&dir, "rank-fast-v1.bin", &fast);
        write(&dir, "rank-fusion-v1.bin", &fusion);
        let report = catalog.verify_dir(&dir).expect("模型字节完整");
        assert_eq!(report.level(), ManifestStatus::Verified);

        // 截断:长度不符,报 corrupt;解码器也明确拒绝,加载器退回 None。
        write(&dir, "rank-fast-v1.bin", &fast[..16]);
        let report = catalog.verify_dir(&dir).expect("可选模型截断");
        assert_eq!(report.level(), ManifestStatus::Degraded);
        assert_eq!(report.status(ID_RANK_FAST), Some(AssetFileStatus::Corrupt));
        assert!(TreeEnsemble::decode(&fast[..16]).is_err());

        // 同一长度下篡改字节:摘要不符,仍报 corrupt。
        let mut tampered = fast.clone();
        tampered[7] ^= 0xff;
        write(&dir, "rank-fast-v1.bin", &tampered);
        let report = catalog.verify_dir(&dir).expect("可选模型篡改");
        assert_eq!(report.status(ID_RANK_FAST), Some(AssetFileStatus::Corrupt));
        assert!(TreeEnsemble::decode(&tampered).is_err());

        // 特征表不匹配:文件完好也报 schema_mismatch,清单整体降级。
        let stale = manifest(vec![
            entry(
                ID_MAIN_DICT,
                "main.pyd4",
                AssetRequirement::Required,
                b"main-dict-bytes",
                None,
            ),
            entry(
                ID_RANK_FUSION,
                "rank-fusion-v1.bin",
                AssetRequirement::Optional,
                &fusion,
                Some(FEATURE_SCHEMA_VERSION + 1),
            ),
        ]);
        let report = stale.verify_dir(&dir).expect("特征表不匹配不是拒绝");
        assert_eq!(report.level(), ManifestStatus::Degraded);
        assert_eq!(
            report.status(ID_RANK_FUSION),
            Some(AssetFileStatus::SchemaMismatch)
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 篡改、长度不符、重复 ID/路径与路径穿越都必须被校验拒绝。
    #[test]
    fn verify_dir_rejects_tampering_and_unsafe_manifests() {
        let dir = temp_dir("reject");
        let manifest = full_assets(&dir);
        manifest
            .verify_dir(&dir)
            .expect("完整清单先通过,后文才有意义");

        // 必需资产篡改字节(长度不变):拒绝。
        write(&dir, "main.pyd4", b"main-dict-bytez");
        assert!(matches!(
            manifest.verify_dir(&dir),
            Err(ManifestError::RequiredAssetBad { .. })
        ));

        // 必需资产长度不符:同样拒绝。
        write(&dir, "main.pyd4", b"main");
        assert!(matches!(
            manifest.verify_dir(&dir),
            Err(ManifestError::RequiredAssetBad { .. })
        ));
        write(&dir, "main.pyd4", b"main-dict-bytes");

        // 必需资产缺失:拒绝。
        std::fs::remove_file(dir.join("main.pyd4")).unwrap();
        assert!(matches!(
            manifest.verify_dir(&dir),
            Err(ManifestError::RequiredAssetBad { .. })
        ));
        write(&dir, "main.pyd4", b"main-dict-bytes");

        // 重复逻辑 ID。
        let mut duplicate = manifest.clone();
        duplicate.assets.push(duplicate.assets[0].clone());
        assert_eq!(
            duplicate.validate(),
            Err(ManifestError::DuplicateId(ID_MAIN_DICT.into()))
        );

        // 重复物理文件名(不同 ID)。
        let mut same_path = manifest.clone();
        let mut twin = same_path.assets[1].clone();
        twin.id = "collocation-copy".into();
        same_path.assets.push(twin);
        assert_eq!(
            same_path.validate(),
            Err(ManifestError::DuplicatePath("collocation.bin".into()))
        );

        // 路径穿越、绝对路径、反斜杠与空路径全部拒绝。
        for path in [
            "../main.pyd4",
            "..\\main.pyd4",
            "/etc/passwd",
            "C:\\main.pyd4",
            "nested/main.pyd4",
            "",
        ] {
            let mut unsafe_manifest = manifest.clone();
            unsafe_manifest.assets[0].path = path.to_string();
            assert!(
                matches!(
                    unsafe_manifest.validate(),
                    Err(ManifestError::UnsafePath { .. })
                ),
                "路径 {path:?} 应被拒绝"
            );
        }

        // SHA-256 必须是小写 64 位;长度为 0 也拒绝。
        let mut bad_hash = manifest.clone();
        bad_hash.assets[0].sha256 = "ABC".into();
        assert_eq!(
            bad_hash.validate(),
            Err(ManifestError::InvalidSha256(ID_MAIN_DICT.into()))
        );
        let mut zero = manifest.clone();
        zero.assets[0].bytes = 0;
        assert_eq!(
            zero.validate(),
            Err(ManifestError::InvalidLength(ID_MAIN_DICT.into()))
        );

        // 必需的逻辑 ID 不能从清单里消失。
        let mut missing = manifest.clone();
        missing.assets.retain(|entry| entry.id != ID_MAIN_DICT);
        assert_eq!(
            missing.validate(),
            Err(ManifestError::MissingRequiredAsset(ID_MAIN_DICT.into()))
        );

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 主词典与模型全部故障时,个人记忆可用性不跟着掉。
    #[test]
    fn emergency_keeps_personal_memory_available() {
        assert_eq!(
            memory_availability(PersonalMemoryStore::Writable),
            MemoryAvailability::Available
        );
        assert_eq!(
            memory_availability(PersonalMemoryStore::ReadOnly),
            MemoryAvailability::DegradedReadOnly
        );
        assert_eq!(
            memory_availability(PersonalMemoryStore::Unavailable),
            MemoryAvailability::Unavailable
        );
        for level in [
            ProductionDegradeLevel::Full,
            ProductionDegradeLevel::NoNeural,
            ProductionDegradeLevel::NoConditional,
            ProductionDegradeLevel::DictionaryOnly,
            ProductionDegradeLevel::Emergency,
        ] {
            assert_eq!(
                memory_availability(PersonalMemoryStore::Writable),
                MemoryAvailability::Available,
                "{level:?} 不允许影响个人记忆"
            );
        }
        assert_eq!(
            MemoryAvailability::parse(MemoryAvailability::DegradedReadOnly.as_str()),
            Some(MemoryAvailability::DegradedReadOnly)
        );
    }

    /// 清单 JSON 往返无损,plus 缺清单、损坏清单的状态标签。
    #[test]
    fn manifest_round_trips_and_reports_status_labels() {
        let dir = temp_dir("json");
        let manifest = full_assets(&dir);
        let bytes = manifest.to_json().unwrap();
        let text = String::from_utf8(bytes.clone()).unwrap();
        assert!(text.contains("\"schema_version\": 1"), "{text}");
        assert!(text.contains("\"main-dict-v4\""), "{text}");
        assert!(text.contains("\"required\""), "{text}");
        let back = AssetManifest::from_json(&bytes).expect("decode");
        assert_eq!(back, manifest);

        // 没有清单:missing,不误报损坏。
        assert_eq!(check_dir(&dir).status, ManifestStatus::Missing);
        assert!(!ManifestStatus::Missing.is_present());

        // 清单写进目录:verified。
        write(&dir, MANIFEST_FILE, &bytes);
        let check = check_dir(&dir);
        assert_eq!(check.status, ManifestStatus::Verified);
        assert_eq!(
            check.status_of(ID_CONDITIONAL),
            Some(AssetFileStatus::Verified)
        );

        // 可选资产丢失:degraded。
        std::fs::remove_file(dir.join("conditional.bin")).unwrap();
        assert_eq!(check_dir(&dir).status, ManifestStatus::Degraded);

        // 清单本身坏掉:corrupt。
        write(&dir, MANIFEST_FILE, b"{ not json");
        assert_eq!(check_dir(&dir).status, ManifestStatus::Corrupt);

        // 清单结构不对(必需资产缺失声明):corrupt。
        write(&dir, MANIFEST_FILE, &serde_json::to_vec(&manifest).unwrap());
        std::fs::remove_file(dir.join("main.pyd4")).unwrap();
        assert_eq!(check_dir(&dir).status, ManifestStatus::Corrupt);

        let labels: Vec<&str> = [
            ManifestStatus::Missing,
            ManifestStatus::Verified,
            ManifestStatus::Degraded,
            ManifestStatus::Corrupt,
        ]
        .into_iter()
        .map(ManifestStatus::as_str)
        .collect();
        assert_eq!(labels, ["missing", "verified", "degraded", "corrupt"]);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 结构版本与运行时版本是硬门控,预发布后缀不参与比较。
    #[test]
    fn schema_and_runtime_versions_are_gated() {
        let dir = temp_dir("versions");
        let manifest = full_assets(&dir);
        assert!(manifest.check_runtime_version("0.1.0").is_ok());
        assert!(manifest.check_runtime_version("0.3.0-beta.9").is_ok());
        assert!(matches!(
            manifest.check_runtime_version("0.0.9"),
            Err(ManifestError::RuntimeTooOld { .. })
        ));
        assert!(matches!(
            manifest.check_runtime_version("nope"),
            Err(ManifestError::InvalidVersion { .. })
        ));

        let mut newer = manifest.clone();
        newer.schema_version = MANIFEST_SCHEMA_VERSION + 1;
        assert!(matches!(
            newer.validate(),
            Err(ManifestError::Schema { .. })
        ));

        let mut stale = manifest.clone();
        stale.feature_schema = FEATURE_SCHEMA_VERSION + 1;
        assert!(matches!(
            stale.validate(),
            Err(ManifestError::FeatureSchema { .. })
        ));

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 双向/填空模型是可选资产:缺失或损坏只影响自己,不改变五级降级。
    #[test]
    fn the_bidirectional_asset_is_optional_and_degrades_to_the_current_ar_model() {
        let (id, path, requirement, degrade) = PRODUCTION_ASSETS
            .iter()
            .find(|(id, _, _, _)| *id == ID_RERANK_BIDIRECTIONAL)
            .copied()
            .expect("双向模型必须进正式资产表");
        assert_eq!(id, "rerank-bidirectional-v1");
        assert_eq!(path, "rerank-bidirectional-v1.bin");
        assert_eq!(requirement, AssetRequirement::Optional);
        assert_eq!(degrade, DegradeBehavior::FallbackDeterministic);
        // 可选资产不参与「必需」判定:缺了也不许拒绝启动。
        assert!(!required_ids().any(|required| required == ID_RERANK_BIDIRECTIONAL));

        // 只声明重排模型的最小清单里再加一条缺失的双向模型:
        // 结构校验通过,verify 只把它记成 Missing,汇总状态仍是 Degraded。
        let dir = temp_dir("bidirectional");
        let rerank = b"rerank-unified-bytes";
        write(&dir, "rerank-unified.safetensors", rerank);
        let mut manifest = manifest(vec![
            entry(
                ID_MAIN_DICT,
                "main.pyd4",
                AssetRequirement::Required,
                b"main-dict-bytes",
                None,
            ),
            entry(
                ID_RERANK_UNIFIED,
                "rerank-unified.safetensors",
                AssetRequirement::Recommended,
                rerank,
                None,
            ),
        ]);
        write(&dir, "main.pyd4", b"main-dict-bytes");
        manifest.assets.push(entry(
            ID_RERANK_BIDIRECTIONAL,
            "rerank-bidirectional-v1.bin",
            AssetRequirement::Optional,
            b"not-there",
            None,
        ));
        assert_eq!(manifest.validate(), Ok(()));
        let report = manifest.verify_dir(&dir).expect("可选资产缺失不得拒绝启动");
        assert_eq!(
            report.status(ID_RERANK_BIDIRECTIONAL),
            Some(AssetFileStatus::Missing)
        );
        assert_eq!(report.level(), ManifestStatus::Degraded);

        // 文件存在但内容/摘要不符:只把自己标成 Corrupt,其余资产照常可用。
        write(&dir, "rerank-bidirectional-v1.bin", b"tampered!");
        let report = manifest.verify_dir(&dir).expect("损坏也只降级");
        assert_eq!(
            report.status(ID_RERANK_BIDIRECTIONAL),
            Some(AssetFileStatus::Corrupt)
        );
        assert!(report.is_verified(ID_RERANK_UNIFIED));
        assert_eq!(report.level(), ManifestStatus::Degraded);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// Stage M1 的双向 Transformer 也是一个可选资产:物理文件名与 `LYBD` 夹具不同,
    /// 缺失或损坏时只降级,不拒绝启动,也不影响 `LYBD` 资产。
    #[test]
    fn the_bidirectional_transformer_asset_is_optional_and_has_its_own_file() {
        let (id, path, requirement, degrade) = PRODUCTION_ASSETS
            .iter()
            .find(|(id, _, _, _)| *id == ID_RERANK_BIDIRECTIONAL_TRANSFORMER)
            .copied()
            .expect("双向 Transformer 必须进正式资产表");
        assert_eq!(id, "rerank-bidirectional-transformer-v1");
        assert_eq!(path, "rerank-bidirectional-v1.safetensors");
        assert_eq!(requirement, AssetRequirement::Optional);
        assert_eq!(degrade, DegradeBehavior::FallbackDeterministic);
        assert!(
            !required_ids().any(|required| required == ID_RERANK_BIDIRECTIONAL_TRANSFORMER),
            "可选资产缺了不许拒绝启动"
        );
        // 两个双向资产互不等同:一个装 `LYBD`,一个装 Safetensors。
        let (_, legacy, _, _) = PRODUCTION_ASSETS
            .iter()
            .find(|(id, _, _, _)| *id == ID_RERANK_BIDIRECTIONAL)
            .copied()
            .expect("LYBD 资产仍在表里");
        assert_ne!(legacy, path);

        // 缺失只把自己记成 Missing,汇总状态是 Degraded,主词典与 AR 模型照常可用。
        let dir = temp_dir("bidirectional-transformer");
        let rerank = b"rerank-unified-bytes";
        write(&dir, "rerank-unified.safetensors", rerank);
        write(&dir, "main.pyd4", b"main-dict-bytes");
        let manifest = manifest(vec![
            entry(
                ID_MAIN_DICT,
                "main.pyd4",
                AssetRequirement::Required,
                b"main-dict-bytes",
                None,
            ),
            entry(
                ID_RERANK_UNIFIED,
                "rerank-unified.safetensors",
                AssetRequirement::Recommended,
                rerank,
                None,
            ),
            entry(
                ID_RERANK_BIDIRECTIONAL_TRANSFORMER,
                "rerank-bidirectional-v1.safetensors",
                AssetRequirement::Optional,
                b"absent",
                None,
            ),
        ]);
        assert_eq!(manifest.validate(), Ok(()));
        let report = manifest.verify_dir(&dir).expect("可选资产缺失不得拒绝启动");
        assert_eq!(
            report.status(ID_RERANK_BIDIRECTIONAL_TRANSFORMER),
            Some(AssetFileStatus::Missing)
        );
        assert!(report.is_verified(ID_MAIN_DICT));
        assert!(report.is_verified(ID_RERANK_UNIFIED));
        assert_eq!(report.level(), ManifestStatus::Degraded);

        // 文件存在但摘要不符:只把自己标成 Corrupt。
        write(&dir, "rerank-bidirectional-v1.safetensors", b"tampered");
        let report = manifest.verify_dir(&dir).expect("损坏也只降级");
        assert_eq!(
            report.status(ID_RERANK_BIDIRECTIONAL_TRANSFORMER),
            Some(AssetFileStatus::Corrupt)
        );
        assert!(report.is_verified(ID_MAIN_DICT));
        assert_eq!(report.level(), ManifestStatus::Degraded);

        let _ = std::fs::remove_dir_all(dir);
    }

    /// 生产资产表的逻辑 ID 与物理文件名一一对应且路径安全。
    #[test]
    fn production_asset_table_is_self_consistent() {
        let mut ids = HashSet::new();
        let mut paths = HashSet::new();
        for (id, path, requirement, degrade) in PRODUCTION_ASSETS {
            assert!(ids.insert(*id), "重复逻辑 ID {id}");
            assert!(paths.insert(*path), "重复物理文件名 {path}");
            assert!(is_safe_asset_path(path), "路径不安全 {path}");
            assert_eq!(
                AssetRequirement::parse(requirement.as_str()),
                Some(*requirement)
            );
            assert_eq!(DegradeBehavior::parse(degrade.as_str()), Some(*degrade));
        }
        // 名称冲突已解决:条件模型资产不叫 `conditional-index-v1` 的 bin。
        assert_eq!(
            AssetRequirement::parse("required"),
            Some(AssetRequirement::Required)
        );
        assert_eq!(AssetRequirement::parse("nope"), None);
        assert_eq!(DegradeBehavior::parse("nope"), None);
    }
}
