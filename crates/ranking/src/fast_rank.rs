//! 第一级快速排序:纯 Rust `f32` GBDT/LambdaMART 运行时。
//!
//! 模型是固定上限的小型树集成:最多 [`MAX_TREES`] 棵树、最大深度
//! [`MAX_DEPTH`]、特征数不超过 [`crate::MAX_FEATURES`]。每个分裂节点显式保存
//! `feature`、`threshold`、`default_left`、左右子节点索引与叶节点权重;缺失
//! 特征按 `default_left` 路由,不因 `NaN` 走错或 panic。
//!
//! 二进制格式(全部小端):
//!
//! ```text
//! magic "LYGB" (4) | format u16 | schema u16 | tree_count u16 |
//! max_depth u8 | feature_count u16 | reserved u8
//! [format 3 only: alpha f32 | lambda f32 | clamp f32]
//! tree * { node_count u16 | node * 16 bytes }
//! checksum u32 (FNV-1a over all preceding bytes)
//!
//! node = kind u8 | default_left u8 | feature u16 | threshold f32 |
//!        left u16 | right u16 | weight f32
//! ```
//!
//! Format v1(绝对分)与 v2(残差)没有参数块,逐字节保持旧布局;Format v3
//! (神经残差)在固定头后追加 12 字节参数块,校验和覆盖参数块。
//!
//! 没有模型时 [`FastRanker`] 按基础分确定性回退;人工置顶等 [`Placement`]
//! 保护在排序键里始终优先于普通竞争分。

use crate::candidate::{CandidateId, CandidatePool};
use crate::context::SurroundingContext;
use crate::features::{
    ContextReliability, FEATURE_SCHEMA_VERSION, FastFeatureInput, FeatureMask, FeatureVector,
    MAX_FEATURES, MIN_SUPPORTED_FEATURE_SCHEMA_VERSION, SCHEMA_V2_MAX_FEATURES, ScopeCategory,
    extract_fast_features,
};
use crate::intent::InputIntent;
use crate::publish::RankedCandidate;

/// 模型二进制魔数。
pub const MODEL_MAGIC: [u8; 4] = *b"LYGB";
/// 模型格式版本(绝对分数模式)。
pub const MODEL_FORMAT_VERSION: u16 = 1;
/// 残差模型格式版本(`base_score + clamp(tree_score, -RESIDUAL_SCORE_CLAMP, RESIDUAL_SCORE_CLAMP)`)。
pub const MODEL_FORMAT_VERSION_RESIDUAL: u16 = 2;
/// 神经残差模型格式版本:
/// `base + alpha * G_B + lambda * clamp(tree_score, -clamp, clamp)`。
///
/// 二进制布局在 14 字节固定头之后追加 12 字节小端参数块
/// `alpha | lambda | clamp`,随后才是树数据;校验和覆盖参数块。
pub const MODEL_FORMAT_VERSION_NEURAL_RESIDUAL: u16 = 3;
/// `NeuralResidual` 参数的合法上限(与 Python 导出器共享同一契约)。
pub const NEURAL_RESIDUAL_ALPHA_MAX: f32 = 4.0;
/// 残差项缩放系数上限。
pub const NEURAL_RESIDUAL_LAMBDA_MAX: f32 = 4.0;
/// 残差钳位上限。
pub const NEURAL_RESIDUAL_CLAMP_MAX: f32 = 16.0;
/// 残差模式的单候选幅度硬界(nat):双向竞争最大相对摆幅 16.0,覆盖验证集 >95% 可达整句错例间距,同时保护分布外输入。
pub const RESIDUAL_SCORE_CLAMP: f64 = 8.0;
/// 最多树数。
pub const MAX_TREES: usize = 128;
/// 最大树深(根到叶的边数)。
pub const MAX_DEPTH: u8 = 6;
/// 深度 [`MAX_DEPTH`] 的满二叉树节点上限。
pub const MAX_NODES_PER_TREE: usize = (1usize << (MAX_DEPTH as usize + 1)) - 1;
/// 单个节点记录的字节数。
pub const NODE_BYTES: usize = 16;
/// 固定头字节数(不含校验和)。
pub const HEADER_BYTES: usize = 14;
const FNV_OFFSET_BASIS: u32 = 0x811c_9dc5;
const FNV_PRIME: u32 = 0x0100_0193;

/// 节点类型。
#[derive(Clone, Copy, Debug, Eq, PartialEq, Hash)]
pub enum NodeKind {
    /// 分裂节点。
    Internal,
    /// 叶节点。
    Leaf,
}

impl NodeKind {
    const fn code(self) -> u8 {
        match self {
            Self::Internal => 0,
            Self::Leaf => 1,
        }
    }

    fn from_code(code: u8) -> Option<Self> {
        match code {
            0 => Some(Self::Internal),
            1 => Some(Self::Leaf),
            _ => None,
        }
    }
}

/// 一个扁平的树节点。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct TreeNode {
    /// 节点类型。
    pub kind: NodeKind,
    /// 分裂特征索引。叶节点为 0。
    pub feature: u16,
    /// 分裂阈值。叶节点为 0。
    pub threshold: f32,
    /// 特征缺失时是否走左子树。
    pub default_left: bool,
    /// 左子节点索引。
    pub left: u16,
    /// 右子节点索引。
    pub right: u16,
    /// 叶节点权重;分裂节点为 0。
    pub weight: f32,
}

impl TreeNode {
    /// 分裂节点。
    pub const fn internal(
        feature: u16,
        threshold: f32,
        default_left: bool,
        left: u16,
        right: u16,
    ) -> Self {
        Self {
            kind: NodeKind::Internal,
            feature,
            threshold,
            default_left,
            left,
            right,
            weight: 0.0,
        }
    }

    /// 叶节点。
    pub const fn leaf(weight: f32) -> Self {
        Self {
            kind: NodeKind::Leaf,
            feature: 0,
            threshold: 0.0,
            default_left: false,
            left: 0,
            right: 0,
            weight,
        }
    }
}

/// 一棵树,`nodes[0]` 固定为根。
#[derive(Clone, Debug, PartialEq)]
pub struct DecisionTree {
    nodes: Vec<TreeNode>,
}

impl DecisionTree {
    /// 用节点列表建树;结构校验由 [`TreeEnsemble::from_trees`] 完成。
    pub fn new(nodes: Vec<TreeNode>) -> Self {
        Self { nodes }
    }

    /// 节点列表。
    pub fn nodes(&self) -> &[TreeNode] {
        &self.nodes
    }

    /// 节点数。
    pub fn len(&self) -> usize {
        self.nodes.len()
    }

    /// 是否为空树。
    pub fn is_empty(&self) -> bool {
        self.nodes.is_empty()
    }
}

/// 树集成打分模式。
///
/// 枚举本身保持 `Copy + Eq + Hash`,不含浮点字段;`NeuralResidual` 的参数存放
/// 在 [`TreeEnsemble`] 上,通过 [`TreeEnsemble::neural_residual_params`] 读取。
/// 这样既有的 `Eq`/`Hash` 派生与调用方都不需要改变。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum ScoreMode {
    /// 绝对打分(格式 v1):直接使用树集成输出。
    #[default]
    Absolute,
    /// 残差打分(格式 v2):在候选 `legacy_score` 上叠加有界树残差。
    Residual,
    /// 神经残差打分(格式 v3):保留裸双向增益,再由树学习剩余误差。
    NeuralResidual,
}

impl ScoreMode {
    const fn format_version(self) -> u16 {
        match self {
            Self::Absolute => MODEL_FORMAT_VERSION,
            Self::Residual => MODEL_FORMAT_VERSION_RESIDUAL,
            Self::NeuralResidual => MODEL_FORMAT_VERSION_NEURAL_RESIDUAL,
        }
    }

    fn from_format_version(version: u16) -> Option<Self> {
        match version {
            MODEL_FORMAT_VERSION => Some(Self::Absolute),
            MODEL_FORMAT_VERSION_RESIDUAL => Some(Self::Residual),
            MODEL_FORMAT_VERSION_NEURAL_RESIDUAL => Some(Self::NeuralResidual),
            _ => None,
        }
    }
}

/// 神经残差模式的三个可训练/可搜索参数。
///
/// * `alpha`:裸双向增益 `G_B` 的缩放;
/// * `lambda`:树残差的缩放;
/// * `clamp`:树残差单候选幅度硬界。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct NeuralResidualParams {
    /// 裸双向增益系数,`0.0..=4.0`。
    pub alpha: f32,
    /// 树残差系数,`0.0..=4.0`。
    pub lambda: f32,
    /// 树残差钳位,`0.0 < clamp <= 16.0`。
    pub clamp: f32,
}

impl NeuralResidualParams {
    /// 校验三个参数;任何非有限或越界值都返回 `false`。
    pub fn is_valid(&self) -> bool {
        self.alpha.is_finite()
            && self.lambda.is_finite()
            && self.clamp.is_finite()
            && (0.0..=NEURAL_RESIDUAL_ALPHA_MAX).contains(&self.alpha)
            && (0.0..=NEURAL_RESIDUAL_LAMBDA_MAX).contains(&self.lambda)
            && self.clamp > 0.0
            && self.clamp <= NEURAL_RESIDUAL_CLAMP_MAX
    }
}

/// 一个 GBDT 树集成。
#[derive(Clone, Debug, PartialEq)]
pub struct TreeEnsemble {
    trees: Vec<DecisionTree>,
    max_depth: u8,
    feature_count: u16,
    feature_schema_version: u16,
    score_mode: ScoreMode,
    /// 仅 [`ScoreMode::NeuralResidual`] 使用;其余模式必须为 `None`。
    neural_residual: Option<NeuralResidualParams>,
}

impl TreeEnsemble {
    /// 从内存结构建绝对分模型(格式 v1),并做全部上限与结构校验。
    pub fn from_trees(
        trees: Vec<DecisionTree>,
        max_depth: u8,
        feature_count: u16,
    ) -> Result<Self, TreeEnsembleError> {
        Self::from_trees_with_mode(trees, max_depth, feature_count, ScoreMode::Absolute, None)
    }

    /// 从内存结构建残差模型(格式 v2),并做全部上限与结构校验。
    pub fn from_trees_residual(
        trees: Vec<DecisionTree>,
        max_depth: u8,
        feature_count: u16,
    ) -> Result<Self, TreeEnsembleError> {
        Self::from_trees_with_mode(trees, max_depth, feature_count, ScoreMode::Residual, None)
    }

    /// 从内存结构建神经残差模型(格式 v3,Schema v3)。
    pub fn from_trees_neural_residual(
        trees: Vec<DecisionTree>,
        max_depth: u8,
        feature_count: u16,
        params: NeuralResidualParams,
    ) -> Result<Self, TreeEnsembleError> {
        Self::from_trees_with_mode(
            trees,
            max_depth,
            feature_count,
            ScoreMode::NeuralResidual,
            Some(params),
        )
    }

    fn from_trees_with_mode(
        trees: Vec<DecisionTree>,
        max_depth: u8,
        feature_count: u16,
        score_mode: ScoreMode,
        neural_residual: Option<NeuralResidualParams>,
    ) -> Result<Self, TreeEnsembleError> {
        // 0..132 的语义在 v2/v3 完全相同。用旧上限构造的 v1/v2 模型继续声明
        // Schema v2,使既有内存模型与夹具编码逐字节不变;声明了 132 以上
        // 特征的模型必须使用 Schema v3。Format v3 一律声明 Schema v3。
        let feature_schema_version = if score_mode == ScoreMode::NeuralResidual
            || usize::from(feature_count) > SCHEMA_V2_MAX_FEATURES
        {
            FEATURE_SCHEMA_VERSION as u16
        } else {
            MIN_SUPPORTED_FEATURE_SCHEMA_VERSION as u16
        };
        let ensemble = Self {
            trees,
            max_depth,
            feature_count,
            feature_schema_version,
            score_mode,
            neural_residual,
        };
        ensemble.validate()?;
        Ok(ensemble)
    }

    /// 打分模式(绝对分、有界残差或神经残差)。
    pub fn score_mode(&self) -> ScoreMode {
        self.score_mode
    }

    /// 神经残差参数;只有 [`ScoreMode::NeuralResidual`] 模型返回 `Some`。
    pub fn neural_residual_params(&self) -> Option<NeuralResidualParams> {
        self.neural_residual
    }

    /// 树列表。
    pub fn trees(&self) -> &[DecisionTree] {
        &self.trees
    }

    /// 声明最大深度。
    pub fn max_depth(&self) -> u8 {
        self.max_depth
    }

    /// 模型使用的特征数。
    pub fn feature_count(&self) -> u16 {
        self.feature_count
    }

    /// 模型训练时的特征表版本。
    pub fn feature_schema_version(&self) -> u16 {
        self.feature_schema_version
    }

    /// 严格校验模型上限与每棵树的连通性、深度和节点字段。
    ///
    /// 兼容 Schema v2(最多 132 特征)与 Schema v3(最多 148 特征);其他
    /// 版本明确拒绝。
    pub fn validate(&self) -> Result<(), TreeEnsembleError> {
        let max_features = max_features_for_schema(self.feature_schema_version)?;
        match (self.score_mode, self.neural_residual) {
            (ScoreMode::NeuralResidual, Some(params)) if params.is_valid() => {}
            (ScoreMode::NeuralResidual, Some(params)) => {
                return Err(TreeEnsembleError::InvalidNeuralResidualParams {
                    alpha: params.alpha,
                    lambda: params.lambda,
                    clamp: params.clamp,
                });
            }
            (ScoreMode::NeuralResidual, None) => {
                return Err(TreeEnsembleError::MissingNeuralResidualParams);
            }
            (_, Some(params)) => {
                return Err(TreeEnsembleError::UnexpectedNeuralResidualParams {
                    alpha: params.alpha,
                    lambda: params.lambda,
                    clamp: params.clamp,
                });
            }
            (_, None) => {}
        }
        if self.trees.is_empty() {
            return Err(TreeEnsembleError::EmptyEnsemble);
        }
        if self.trees.len() > MAX_TREES {
            return Err(TreeEnsembleError::TooManyTrees {
                found: self.trees.len(),
                max: MAX_TREES,
            });
        }
        if self.max_depth == 0 || self.max_depth > MAX_DEPTH {
            return Err(TreeEnsembleError::InvalidMaxDepth {
                found: self.max_depth,
                max: MAX_DEPTH,
            });
        }
        if self.feature_count == 0 || usize::from(self.feature_count) > max_features {
            return Err(TreeEnsembleError::InvalidFeatureCount {
                found: self.feature_count,
                max: max_features,
            });
        }
        for (index, tree) in self.trees.iter().enumerate() {
            validate_tree(tree, index, self.max_depth, self.feature_count)?;
        }
        Ok(())
    }

    /// 编码为版本化二进制,末四字节是 FNV-1a 校验和。
    pub fn encode(&self) -> Result<Vec<u8>, TreeEnsembleError> {
        self.validate()?;
        let params = self.neural_residual;
        let param_bytes = if self.score_mode == ScoreMode::NeuralResidual {
            12
        } else {
            0
        };
        let mut bytes = Vec::with_capacity(
            HEADER_BYTES
                + param_bytes
                + 4
                + self
                    .trees
                    .iter()
                    .map(|tree| 2 + tree.len() * NODE_BYTES)
                    .sum::<usize>(),
        );
        bytes.extend_from_slice(&MODEL_MAGIC);
        bytes.extend_from_slice(&self.score_mode.format_version().to_le_bytes());
        bytes.extend_from_slice(&self.feature_schema_version.to_le_bytes());
        let tree_count =
            u16::try_from(self.trees.len()).map_err(|_| TreeEnsembleError::TooManyTrees {
                found: self.trees.len(),
                max: MAX_TREES,
            })?;
        bytes.extend_from_slice(&tree_count.to_le_bytes());
        bytes.push(self.max_depth);
        bytes.extend_from_slice(&self.feature_count.to_le_bytes());
        bytes.push(0);
        if let Some(params) = params {
            bytes.extend_from_slice(&params.alpha.to_le_bytes());
            bytes.extend_from_slice(&params.lambda.to_le_bytes());
            bytes.extend_from_slice(&params.clamp.to_le_bytes());
        }
        for tree in &self.trees {
            let node_count =
                u16::try_from(tree.len()).map_err(|_| TreeEnsembleError::TooManyNodes {
                    tree: 0,
                    found: tree.len(),
                    max: MAX_NODES_PER_TREE,
                })?;
            bytes.extend_from_slice(&node_count.to_le_bytes());
            for node in tree.nodes() {
                bytes.push(node.kind.code());
                bytes.push(u8::from(node.default_left));
                bytes.extend_from_slice(&node.feature.to_le_bytes());
                bytes.extend_from_slice(&node.threshold.to_le_bytes());
                bytes.extend_from_slice(&node.left.to_le_bytes());
                bytes.extend_from_slice(&node.right.to_le_bytes());
                bytes.extend_from_slice(&node.weight.to_le_bytes());
            }
        }
        let checksum = fnv1a_32(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        Ok(bytes)
    }

    /// 解码并严格校验。损坏、截断、版本不符或校验和错误都返回明确错误。
    pub fn decode(bytes: &[u8]) -> Result<Self, TreeEnsembleError> {
        if bytes.len() < HEADER_BYTES + 4 {
            return Err(TreeEnsembleError::Truncated {
                needed: HEADER_BYTES + 4,
                available: bytes.len(),
            });
        }
        let magic: [u8; 4] = bytes[0..4]
            .try_into()
            .map_err(|_| TreeEnsembleError::InvalidHeader)?;
        if magic != MODEL_MAGIC {
            return Err(TreeEnsembleError::BadMagic { found: magic });
        }
        let format_version = u16::from_le_bytes([bytes[4], bytes[5]]);
        let score_mode = ScoreMode::from_format_version(format_version).ok_or(
            TreeEnsembleError::UnsupportedFormat {
                found: format_version,
                supported: MODEL_FORMAT_VERSION_NEURAL_RESIDUAL,
            },
        )?;
        let schema_version = u16::from_le_bytes([bytes[6], bytes[7]]);
        let max_features = max_features_for_schema(schema_version)?;
        let tree_count = u16::from_le_bytes([bytes[8], bytes[9]]) as usize;
        let max_depth = bytes[10];
        let feature_count = u16::from_le_bytes([bytes[11], bytes[12]]);
        if bytes[13] != 0 {
            return Err(TreeEnsembleError::InvalidReserved { found: bytes[13] });
        }

        let data_len = bytes.len() - 4;
        let expected = u32::from_le_bytes(
            bytes[data_len..]
                .try_into()
                .map_err(|_| TreeEnsembleError::InvalidHeader)?,
        );
        let actual = fnv1a_32(&bytes[..data_len]);
        if expected != actual {
            return Err(TreeEnsembleError::ChecksumMismatch {
                expected: actual,
                actual: expected,
            });
        }

        let mut cursor = HEADER_BYTES;
        let neural_residual = if score_mode == ScoreMode::NeuralResidual {
            if data_len - cursor < 12 {
                return Err(TreeEnsembleError::Truncated {
                    needed: cursor + 12,
                    available: data_len,
                });
            }
            let params = NeuralResidualParams {
                alpha: f32::from_le_bytes(
                    bytes[cursor..cursor + 4]
                        .try_into()
                        .map_err(|_| TreeEnsembleError::InvalidHeader)?,
                ),
                lambda: f32::from_le_bytes(
                    bytes[cursor + 4..cursor + 8]
                        .try_into()
                        .map_err(|_| TreeEnsembleError::InvalidHeader)?,
                ),
                clamp: f32::from_le_bytes(
                    bytes[cursor + 8..cursor + 12]
                        .try_into()
                        .map_err(|_| TreeEnsembleError::InvalidHeader)?,
                ),
            };
            if !params.is_valid() {
                return Err(TreeEnsembleError::InvalidNeuralResidualParams {
                    alpha: params.alpha,
                    lambda: params.lambda,
                    clamp: params.clamp,
                });
            }
            cursor += 12;
            Some(params)
        } else {
            None
        };

        if tree_count == 0 {
            return Err(TreeEnsembleError::EmptyEnsemble);
        }
        if tree_count > MAX_TREES {
            return Err(TreeEnsembleError::TooManyTrees {
                found: tree_count,
                max: MAX_TREES,
            });
        }
        if max_depth == 0 || max_depth > MAX_DEPTH {
            return Err(TreeEnsembleError::InvalidMaxDepth {
                found: max_depth,
                max: MAX_DEPTH,
            });
        }
        if feature_count == 0 || usize::from(feature_count) > max_features {
            return Err(TreeEnsembleError::InvalidFeatureCount {
                found: feature_count,
                max: max_features,
            });
        }

        let mut trees = Vec::with_capacity(tree_count);
        for tree_index in 0..tree_count {
            if data_len - cursor < 2 {
                return Err(TreeEnsembleError::Truncated {
                    needed: cursor + 2,
                    available: data_len,
                });
            }
            let node_count = u16::from_le_bytes([bytes[cursor], bytes[cursor + 1]]) as usize;
            cursor += 2;
            if node_count == 0 {
                return Err(TreeEnsembleError::EmptyTree { tree: tree_index });
            }
            if node_count > MAX_NODES_PER_TREE {
                return Err(TreeEnsembleError::TooManyNodes {
                    tree: tree_index,
                    found: node_count,
                    max: MAX_NODES_PER_TREE,
                });
            }
            let needed = node_count
                .checked_mul(NODE_BYTES)
                .and_then(|bytes| bytes.checked_add(cursor))
                .ok_or(TreeEnsembleError::Truncated {
                    needed: usize::MAX,
                    available: data_len,
                })?;
            if needed > data_len {
                return Err(TreeEnsembleError::Truncated {
                    needed,
                    available: data_len,
                });
            }
            let mut nodes = Vec::with_capacity(node_count);
            for _ in 0..node_count {
                let kind_code = bytes[cursor];
                let default_left_code = bytes[cursor + 1];
                let kind =
                    NodeKind::from_code(kind_code).ok_or(TreeEnsembleError::InvalidNodeKind {
                        tree: tree_index,
                        node: nodes.len(),
                        kind: kind_code,
                    })?;
                if default_left_code > 1 {
                    return Err(TreeEnsembleError::InvalidDefaultLeft {
                        tree: tree_index,
                        node: nodes.len(),
                        found: default_left_code,
                    });
                }
                let feature = u16::from_le_bytes([bytes[cursor + 2], bytes[cursor + 3]]);
                let threshold = f32::from_le_bytes([
                    bytes[cursor + 4],
                    bytes[cursor + 5],
                    bytes[cursor + 6],
                    bytes[cursor + 7],
                ]);
                let left = u16::from_le_bytes([bytes[cursor + 8], bytes[cursor + 9]]);
                let right = u16::from_le_bytes([bytes[cursor + 10], bytes[cursor + 11]]);
                let weight = f32::from_le_bytes([
                    bytes[cursor + 12],
                    bytes[cursor + 13],
                    bytes[cursor + 14],
                    bytes[cursor + 15],
                ]);
                if !threshold.is_finite() {
                    return Err(TreeEnsembleError::NonFiniteThreshold {
                        tree: tree_index,
                        node: nodes.len(),
                        value: threshold,
                    });
                }
                if !weight.is_finite() {
                    return Err(TreeEnsembleError::NonFiniteWeight {
                        tree: tree_index,
                        node: nodes.len(),
                        value: weight,
                    });
                }
                nodes.push(TreeNode {
                    kind,
                    feature,
                    threshold,
                    default_left: default_left_code == 1,
                    left,
                    right,
                    weight,
                });
                cursor += NODE_BYTES;
            }
            trees.push(DecisionTree::new(nodes));
        }
        if cursor != data_len {
            return Err(TreeEnsembleError::TrailingBytes {
                count: data_len - cursor,
            });
        }
        let ensemble = Self {
            trees,
            max_depth,
            feature_count,
            feature_schema_version: schema_version,
            score_mode,
            neural_residual,
        };
        ensemble.validate()?;
        Ok(ensemble)
    }

    /// 对一个候选特征向量打分:按树顺序累加叶权重。
    ///
    /// 缺失或非有限的特征走节点自己的 `default_left`;树结构在建模型时已经
    /// 校验,这里仍保留步数上限,损坏模型不会死循环。
    pub fn score(&self, features: &FeatureVector) -> Result<f32, TreeEnsembleError> {
        // Schema v2 模型只使用 0..132;Schema v3 向量在这些索引上语义完全不变,
        // 因此允许用更新的向量给旧模型前缀打分。反过来(v3 模型 + v2 向量)
        // 仍被拒绝,因为模型可能引用了旧向量没有的组内特征。
        let model_schema = u32::from(self.feature_schema_version);
        let feature_schema = features.schema_version();
        if feature_schema < model_schema || feature_schema > FEATURE_SCHEMA_VERSION {
            return Err(TreeEnsembleError::FeatureSchemaMismatch {
                model: self.feature_schema_version,
                features: features.schema_version(),
            });
        }
        let mut total = 0.0f32;
        for (tree_index, tree) in self.trees.iter().enumerate() {
            let mut index = 0usize;
            let mut steps = 0usize;
            loop {
                let Some(node) = tree.nodes().get(index) else {
                    return Err(TreeEnsembleError::ChildOutOfRange {
                        tree: tree_index,
                        node: index,
                        child: index as u16,
                    });
                };
                steps += 1;
                if steps > tree.len() {
                    return Err(TreeEnsembleError::TreeStructureInvalid { tree: tree_index });
                }
                match node.kind {
                    NodeKind::Leaf => {
                        total += node.weight;
                        break;
                    }
                    NodeKind::Internal => {
                        let go_left = match features.get_by_index(usize::from(node.feature)) {
                            Some(value) if value.is_finite() => value <= node.threshold,
                            _ => node.default_left,
                        };
                        index = usize::from(if go_left { node.left } else { node.right });
                    }
                }
            }
        }
        if total.is_finite() {
            Ok(total)
        } else {
            Err(TreeEnsembleError::NonFiniteScore { value: total })
        }
    }
}

/// 装配期预编译的树集:只保留活跃列、紧凑节点与逐树最大叶值。
///
/// 逐位等价性:
///
/// * 叶权重仍按树序号依次累加进同一个 `f32`;相加顺序与
///   [`TreeEnsemble::score`] 完全相同。
/// * 缺失/非有限特征照旧走节点的 `default_left`,有效值仍是
///   `value <= threshold`。
/// * 活跃列之外的列从不被读取;跳过它们不改变任何分数。
///
/// `tree_max` / `rem_max` 只为可证明等价的上界剪枝准备,不参与正常打分。
#[derive(Clone, Debug)]
pub struct CompiledEnsemble {
    /// 所有树的节点按树序扁平存放在一块连续内存里。
    nodes: Vec<CompiledNode>,
    /// 每棵树根节点的绝对下标。
    roots: Vec<u16>,
    active: Vec<u16>,
    active_mask: FeatureMask,
    tree_max: Vec<f32>,
    rem_max: Vec<f64>,
    score_mode: ScoreMode,
    neural_residual: Option<NeuralResidualParams>,
    feature_schema_version: u16,
    feature_count: u16,
}

/// 8 字节紧凑节点。
///
/// 叶子用 `feature == LEAF_FEATURE` 标记,`value` 存叶权重;内部节点
/// `value` 存阈值,`left`/`right` 存相对当前节点的 i8 偏移(单树最多 127 个
/// 节点,偏移一定落在 i8 内)。
#[repr(C)]
#[derive(Clone, Copy, Debug)]
struct CompiledNode {
    value: f32,
    feature: u8,
    left: i8,
    right: i8,
    default_left: u8,
}

/// 叶子标记;活跃列槽位最大 147,不会与真实特征混淆。
const LEAF_FEATURE: u8 = 0xFF;

impl CompiledEnsemble {
    /// 预测使用的活跃列下标,升序。
    pub fn active_features(&self) -> &[u16] {
        &self.active
    }

    /// 预测使用的活跃列位图。
    pub fn active_mask(&self) -> FeatureMask {
        self.active_mask
    }

    /// 声明使用多少列(与模型头一致)。
    pub fn feature_count(&self) -> u16 {
        self.feature_count
    }

    /// 每棵树的最大叶值。
    pub fn tree_max(&self) -> &[f32] {
        &self.tree_max
    }

    /// 后缀最大和:`rem_max[t] = sum_{u >= t} tree_max[u]`,双精度累加。
    pub fn rem_max(&self) -> &[f64] {
        &self.rem_max
    }

    /// 打分模式。
    pub fn score_mode(&self) -> ScoreMode {
        self.score_mode
    }

    /// 神经残差参数;只有格式 v3 返回 `Some`。
    pub fn neural_residual_params(&self) -> Option<NeuralResidualParams> {
        self.neural_residual
    }

    /// 把特征按活跃列收集进调用方复用的槽位缓冲。
    ///
    /// 缺失列写 `NaN`;树节点对非有限值走 `default_left`,与
    /// [`FeatureVector::get`] 的 `None` 分支逐位一致。
    pub fn gather(&self, features: &FeatureVector, slots: &mut [f32]) {
        debug_assert!(slots.len() >= self.active.len());
        for (slot, feature) in self.active.iter().enumerate() {
            slots[slot] = features
                .get_index(usize::from(*feature))
                .unwrap_or(f32::NAN);
        }
    }

    /// 在已经收集好的活跃槽位上打分;schema 检查由 [`Self::score_vector`] 负责。
    pub fn score_slots(&self, slots: &[f32]) -> Result<f32, TreeEnsembleError> {
        let mut total = 0.0f32;
        for &root in &self.roots {
            let mut index = i32::from(root);
            loop {
                let node = self.nodes[index as usize];
                if node.feature == LEAF_FEATURE {
                    total += node.value;
                    break;
                }
                let value = slots
                    .get(usize::from(node.feature))
                    .copied()
                    .unwrap_or(f32::NAN);
                let go_left = if value.is_finite() {
                    value <= node.value
                } else {
                    node.default_left != 0
                };
                index += i32::from(if go_left { node.left } else { node.right });
            }
        }
        if total.is_finite() {
            Ok(total)
        } else {
            Err(TreeEnsembleError::NonFiniteScore { value: total })
        }
    }

    /// 与 [`TreeEnsemble::score`] 相同的 schema 检查 + 活跃列收集 + 打分。
    pub fn score_vector(
        &self,
        features: &FeatureVector,
        slots: &mut [f32],
    ) -> Result<f32, TreeEnsembleError> {
        let model_schema = u32::from(self.feature_schema_version);
        let feature_schema = features.schema_version();
        if feature_schema < model_schema || feature_schema > FEATURE_SCHEMA_VERSION {
            return Err(TreeEnsembleError::FeatureSchemaMismatch {
                model: self.feature_schema_version,
                features: features.schema_version(),
            });
        }
        self.gather(features, slots);
        self.score_slots(slots)
    }
}

impl TreeEnsemble {
    /// 预编译成运行时用的紧凑形式;结构先完整校验。
    pub fn compile(&self) -> Result<CompiledEnsemble, TreeEnsembleError> {
        self.validate()?;
        let mut used = [false; MAX_FEATURES];
        for (tree_index, tree) in self.trees.iter().enumerate() {
            for (node_index, node) in tree.nodes().iter().enumerate() {
                if node.kind != NodeKind::Internal {
                    continue;
                }
                let index = usize::from(node.feature);
                if index >= MAX_FEATURES {
                    return Err(TreeEnsembleError::FeatureIndexOutOfRange {
                        tree: tree_index,
                        node: node_index,
                        feature: node.feature,
                        feature_count: self.feature_count,
                    });
                }
                used[index] = true;
            }
        }
        let mut slot_of = [u16::MAX; MAX_FEATURES];
        let mut active = Vec::new();
        let mut active_mask = FeatureMask::new();
        for (index, used) in used.iter().enumerate() {
            if *used {
                slot_of[index] = active.len() as u16;
                active.push(index as u16);
                active_mask.insert_index(index);
            }
        }

        let mut nodes: Vec<CompiledNode> = Vec::new();
        let mut roots = Vec::with_capacity(self.trees.len());
        let mut tree_max = Vec::with_capacity(self.trees.len());
        for (tree_index, tree) in self.trees.iter().enumerate() {
            let root = u16::try_from(nodes.len()).expect("compiled nodes fit u16");
            roots.push(root);
            let mut maximum = f32::NEG_INFINITY;
            for (node_index, node) in tree.nodes().iter().enumerate() {
                match node.kind {
                    NodeKind::Leaf => {
                        maximum = maximum.max(node.weight);
                        nodes.push(CompiledNode {
                            value: node.weight,
                            feature: LEAF_FEATURE,
                            left: 0,
                            right: 0,
                            default_left: 0,
                        });
                    }
                    NodeKind::Internal => {
                        let slot = slot_of[usize::from(node.feature)];
                        if slot == u16::MAX {
                            return Err(TreeEnsembleError::FeatureIndexOutOfRange {
                                tree: tree_index,
                                node: node_index,
                                feature: node.feature,
                                feature_count: self.feature_count,
                            });
                        }
                        let left = i32::from(node.left) - node_index as i32;
                        let right = i32::from(node.right) - node_index as i32;
                        debug_assert!((-127..=127).contains(&left));
                        debug_assert!((-127..=127).contains(&right));
                        nodes.push(CompiledNode {
                            value: node.threshold,
                            // 活跃列最多 148,槽位 0..147 不会等于 `LEAF_FEATURE`。
                            feature: u8::try_from(slot).expect("active slot fits u8"),
                            left: left as i8,
                            right: right as i8,
                            default_left: u8::from(node.default_left),
                        });
                    }
                }
            }
            tree_max.push(maximum);
        }
        let mut rem_max = vec![0.0f64; tree_max.len()];
        let mut suffix = 0.0f64;
        for (index, maximum) in tree_max.iter().enumerate().rev() {
            suffix += f64::from(*maximum);
            rem_max[index] = suffix;
        }
        Ok(CompiledEnsemble {
            nodes,
            roots,
            active,
            active_mask,
            tree_max,
            rem_max,
            score_mode: self.score_mode,
            neural_residual: self.neural_residual,
            feature_schema_version: self.feature_schema_version,
            feature_count: self.feature_count,
        })
    }
}

/// 模型解码/校验/推理错误。
#[derive(Clone, Debug, PartialEq)]
pub enum TreeEnsembleError {
    Truncated {
        needed: usize,
        available: usize,
    },
    BadMagic {
        found: [u8; 4],
    },
    UnsupportedFormat {
        found: u16,
        supported: u16,
    },
    SchemaMismatch {
        found: u16,
        supported: u16,
    },
    FeatureSchemaMismatch {
        model: u16,
        features: u32,
    },
    InvalidHeader,
    InvalidReserved {
        found: u8,
    },
    ChecksumMismatch {
        expected: u32,
        actual: u32,
    },
    EmptyEnsemble,
    TooManyTrees {
        found: usize,
        max: usize,
    },
    InvalidMaxDepth {
        found: u8,
        max: u8,
    },
    InvalidFeatureCount {
        found: u16,
        max: usize,
    },
    InvalidNeuralResidualParams {
        alpha: f32,
        lambda: f32,
        clamp: f32,
    },
    MissingNeuralResidualParams,
    UnexpectedNeuralResidualParams {
        alpha: f32,
        lambda: f32,
        clamp: f32,
    },
    EmptyTree {
        tree: usize,
    },
    TooManyNodes {
        tree: usize,
        found: usize,
        max: usize,
    },
    InvalidNodeKind {
        tree: usize,
        node: usize,
        kind: u8,
    },
    InvalidDefaultLeft {
        tree: usize,
        node: usize,
        found: u8,
    },
    FeatureIndexOutOfRange {
        tree: usize,
        node: usize,
        feature: u16,
        feature_count: u16,
    },
    ChildOutOfRange {
        tree: usize,
        node: usize,
        child: u16,
    },
    NodeReused {
        tree: usize,
        node: usize,
    },
    UnreachableNode {
        tree: usize,
        node: usize,
    },
    TreeDepthExceeded {
        tree: usize,
        node: usize,
        depth: u8,
        max: u8,
    },
    TreeStructureInvalid {
        tree: usize,
    },
    NonFiniteThreshold {
        tree: usize,
        node: usize,
        value: f32,
    },
    NonFiniteWeight {
        tree: usize,
        node: usize,
        value: f32,
    },
    NonFiniteScore {
        value: f32,
    },
    TrailingBytes {
        count: usize,
    },
}

impl std::fmt::Display for TreeEnsembleError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated { needed, available } => write!(
                formatter,
                "model is truncated: needs {needed} bytes, has {available}"
            ),
            Self::BadMagic { found } => write!(formatter, "model magic {found:?} is not LYGB"),
            Self::UnsupportedFormat { found, supported } => write!(
                formatter,
                "model format {found} is not supported ({supported})"
            ),
            Self::SchemaMismatch { found, supported } => write!(
                formatter,
                "model feature schema {found} is not supported ({supported})"
            ),
            Self::FeatureSchemaMismatch { model, features } => write!(
                formatter,
                "feature vector schema {features} does not match model schema {model}"
            ),
            Self::InvalidHeader => formatter.write_str("model header is invalid"),
            Self::InvalidReserved { found } => {
                write!(formatter, "model reserved header byte is {found}, not 0")
            }
            Self::ChecksumMismatch { expected, actual } => write!(
                formatter,
                "model checksum {actual:#010x} does not match {expected:#010x}"
            ),
            Self::EmptyEnsemble => formatter.write_str("model has no trees"),
            Self::TooManyTrees { found, max } => {
                write!(formatter, "model has {found} trees, max {max}")
            }
            Self::InvalidMaxDepth { found, max } => {
                write!(formatter, "model max depth {found} is outside 1..={max}")
            }
            Self::InvalidFeatureCount { found, max } => {
                write!(
                    formatter,
                    "model feature count {found} is outside 1..={max}"
                )
            }
            Self::InvalidNeuralResidualParams {
                alpha,
                lambda,
                clamp,
            } => write!(
                formatter,
                "neural residual params alpha={alpha}, lambda={lambda}, clamp={clamp} are                  outside [0, 4], [0, 4], (0, 16]"
            ),
            Self::MissingNeuralResidualParams => {
                formatter.write_str("neural residual model has no parameter block")
            }
            Self::UnexpectedNeuralResidualParams {
                alpha,
                lambda,
                clamp,
            } => write!(
                formatter,
                "non-neural model carries neural residual params                  alpha={alpha}, lambda={lambda}, clamp={clamp}"
            ),
            Self::EmptyTree { tree } => write!(formatter, "tree {tree} has no nodes"),
            Self::TooManyNodes { tree, found, max } => {
                write!(formatter, "tree {tree} has {found} nodes, max {max}")
            }
            Self::InvalidNodeKind { tree, node, kind } => {
                write!(formatter, "tree {tree} node {node} has kind {kind}")
            }
            Self::InvalidDefaultLeft { tree, node, found } => write!(
                formatter,
                "tree {tree} node {node} default_left byte is {found}"
            ),
            Self::FeatureIndexOutOfRange {
                tree,
                node,
                feature,
                feature_count,
            } => write!(
                formatter,
                "tree {tree} node {node} feature {feature} is outside 0..{feature_count}"
            ),
            Self::ChildOutOfRange { tree, node, child } => write!(
                formatter,
                "tree {tree} node {node} child {child} is out of range"
            ),
            Self::NodeReused { tree, node } => {
                write!(
                    formatter,
                    "tree {tree} node {node} is reached more than once"
                )
            }
            Self::UnreachableNode { tree, node } => {
                write!(formatter, "tree {tree} node {node} is unreachable")
            }
            Self::TreeDepthExceeded {
                tree,
                node,
                depth,
                max,
            } => write!(
                formatter,
                "tree {tree} node {node} depth {depth} exceeds {max}"
            ),
            Self::TreeStructureInvalid { tree } => {
                write!(formatter, "tree {tree} is not a well-formed tree")
            }
            Self::NonFiniteThreshold { tree, node, value } => write!(
                formatter,
                "tree {tree} node {node} threshold {value} is not finite"
            ),
            Self::NonFiniteWeight { tree, node, value } => write!(
                formatter,
                "tree {tree} node {node} weight {value} is not finite"
            ),
            Self::NonFiniteScore { value } => {
                write!(formatter, "model produced a non-finite score {value}")
            }
            Self::TrailingBytes { count } => {
                write!(formatter, "model has {count} trailing bytes")
            }
        }
    }
}

impl std::error::Error for TreeEnsembleError {}

/// 某个特征表版本允许的最大特征数。
///
/// Schema v2 固定上限 132;Schema v3 追加 16 维到 148。其他版本明确拒绝,
/// 避免旧运行时静默解释未知索引。
pub fn max_features_for_schema(schema_version: u16) -> Result<usize, TreeEnsembleError> {
    match u32::from(schema_version) {
        MIN_SUPPORTED_FEATURE_SCHEMA_VERSION => Ok(SCHEMA_V2_MAX_FEATURES),
        FEATURE_SCHEMA_VERSION => Ok(MAX_FEATURES),
        _ => Err(TreeEnsembleError::SchemaMismatch {
            found: schema_version,
            supported: FEATURE_SCHEMA_VERSION as u16,
        }),
    }
}

/// FNV-1a 32 位校验和;与 Python 导出器使用同一算法。
pub fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut hash = FNV_OFFSET_BASIS;
    for &byte in bytes {
        hash ^= u32::from(byte);
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn validate_tree(
    tree: &DecisionTree,
    tree_index: usize,
    max_depth: u8,
    feature_count: u16,
) -> Result<(), TreeEnsembleError> {
    if tree.is_empty() {
        return Err(TreeEnsembleError::EmptyTree { tree: tree_index });
    }
    if tree.len() > MAX_NODES_PER_TREE {
        return Err(TreeEnsembleError::TooManyNodes {
            tree: tree_index,
            found: tree.len(),
            max: MAX_NODES_PER_TREE,
        });
    }
    let mut visited = vec![false; tree.len()];
    let mut stack = vec![(0usize, 0u8)];
    let mut visited_count = 0usize;
    while let Some((node_index, depth)) = stack.pop() {
        let Some(node) = tree.nodes().get(node_index) else {
            return Err(TreeEnsembleError::ChildOutOfRange {
                tree: tree_index,
                node: node_index,
                child: node_index as u16,
            });
        };
        if visited[node_index] {
            return Err(TreeEnsembleError::NodeReused {
                tree: tree_index,
                node: node_index,
            });
        }
        visited[node_index] = true;
        visited_count += 1;
        if depth > max_depth {
            return Err(TreeEnsembleError::TreeDepthExceeded {
                tree: tree_index,
                node: node_index,
                depth,
                max: max_depth,
            });
        }
        match node.kind {
            NodeKind::Internal => {
                if node.feature >= feature_count {
                    return Err(TreeEnsembleError::FeatureIndexOutOfRange {
                        tree: tree_index,
                        node: node_index,
                        feature: node.feature,
                        feature_count,
                    });
                }
                if !node.threshold.is_finite() {
                    return Err(TreeEnsembleError::NonFiniteThreshold {
                        tree: tree_index,
                        node: node_index,
                        value: node.threshold,
                    });
                }
                for child in [node.left, node.right] {
                    if usize::from(child) >= tree.len() {
                        return Err(TreeEnsembleError::ChildOutOfRange {
                            tree: tree_index,
                            node: node_index,
                            child,
                        });
                    }
                }
                stack.push((usize::from(node.right), depth + 1));
                stack.push((usize::from(node.left), depth + 1));
            }
            NodeKind::Leaf => {
                if !node.weight.is_finite() {
                    return Err(TreeEnsembleError::NonFiniteWeight {
                        tree: tree_index,
                        node: node_index,
                        value: node.weight,
                    });
                }
            }
        }
    }
    if visited_count != tree.len() {
        let node = visited
            .iter()
            .position(|visited| !*visited)
            .unwrap_or_default();
        return Err(TreeEnsembleError::UnreachableNode {
            tree: tree_index,
            node,
        });
    }
    Ok(())
}

/// 第一级快速排序器的请求输入。
#[derive(Clone, Copy)]
pub struct FastRankRequest<'a> {
    /// 候选池。
    pub pool: &'a CandidatePool,
    /// 光标两侧上下文。
    pub context: &'a SurroundingContext,
    /// 输入语言意图。
    pub intent: InputIntent,
    /// 记忆作用域。
    pub scope: ScopeCategory,
    /// 上下文可靠性。
    pub context_reliability: ContextReliability,
    /// 长期记忆索引是否可用。
    pub memory_available: bool,
    /// 神经模型是否可用。
    pub model_available: bool,
    /// 本帧是否真的产出了模型分。
    pub model_scored: bool,
}

impl<'a> FastRankRequest<'a> {
    /// 最小请求:意图未知、无作用域、记忆与模型不可用。
    pub fn new(pool: &'a CandidatePool, context: &'a SurroundingContext) -> Self {
        Self {
            pool,
            context,
            intent: InputIntent::Unknown,
            scope: ScopeCategory::None,
            context_reliability: ContextReliability::classify(context),
            memory_available: false,
            model_available: false,
            model_scored: false,
        }
    }

    /// 指定输入意图。
    pub fn with_intent(mut self, intent: InputIntent) -> Self {
        self.intent = intent;
        self
    }

    /// 指定记忆作用域。
    pub fn with_scope(mut self, scope: ScopeCategory) -> Self {
        self.scope = scope;
        self
    }

    /// 指定记忆与模型可用性。
    pub fn with_availability(mut self, memory_available: bool, model_available: bool) -> Self {
        self.memory_available = memory_available;
        self.model_available = model_available;
        self
    }

    /// 指定本帧是否产出了模型分。
    pub fn with_model_scored(mut self, model_scored: bool) -> Self {
        self.model_scored = model_scored;
        self
    }
}

/// 第一级快速排序器。
#[derive(Clone, Debug, Default)]
pub struct FastRanker {
    model: Option<TreeEnsemble>,
}

impl FastRanker {
    /// 没有训练模型:始终按基础分与固定并列规则回退。
    pub fn baseline() -> Self {
        Self { model: None }
    }

    /// 装配一个已校验的快速排序模型。
    pub fn with_model(model: TreeEnsemble) -> Result<Self, TreeEnsembleError> {
        model.validate()?;
        Ok(Self { model: Some(model) })
    }

    /// 当前模型。
    pub fn model(&self) -> Option<&TreeEnsemble> {
        self.model.as_ref()
    }

    /// 是否有训练模型。
    pub fn has_model(&self) -> bool {
        self.model.is_some()
    }

    /// 确定性排序。模型推理出错时整体回退到基础分,不发布半个模型结果。
    pub fn rank(&self, request: FastRankRequest<'_>) -> Vec<RankedCandidate> {
        self.rank_checked(request)
            .unwrap_or_else(|_| baseline_rank(request.pool))
    }

    /// 与 [`Self::rank`] 相同,但把模型错误暴露给调用方。
    pub fn rank_checked(
        &self,
        request: FastRankRequest<'_>,
    ) -> Result<Vec<RankedCandidate>, TreeEnsembleError> {
        let Some(model) = self.model.as_ref() else {
            return Ok(baseline_rank(request.pool));
        };
        let mut scored = Vec::with_capacity(request.pool.len());
        for candidate in request.pool.iter() {
            let features = extract_fast_features(&FastFeatureInput {
                candidate,
                context: request.context,
                intent: request.intent,
                scope: request.scope,
                context_reliability: request.context_reliability,
                memory_available: request.memory_available,
                model_available: request.model_available,
                model_scored: request.model_scored,
            });
            let tree_score = f64::from(model.score(&features)?);
            let score = match model.score_mode() {
                ScoreMode::Absolute => tree_score,
                ScoreMode::Residual => {
                    let base = if candidate.legacy_score.is_finite() {
                        candidate.legacy_score
                    } else {
                        0.0
                    };
                    base + tree_score.clamp(-RESIDUAL_SCORE_CLAMP, RESIDUAL_SCORE_CLAMP)
                }
                ScoreMode::NeuralResidual => {
                    // 快速级没有双向证据:只保留树残差项,绝不伪造 `G_B`。
                    let base = if candidate.legacy_score.is_finite() {
                        candidate.legacy_score
                    } else {
                        0.0
                    };
                    let params = model
                        .neural_residual_params()
                        .ok_or(TreeEnsembleError::MissingNeuralResidualParams)?;
                    let clamp = f64::from(params.clamp);
                    base + f64::from(params.lambda) * tree_score.clamp(-clamp, clamp)
                }
            };
            scored.push((candidate.id, score));
        }
        Ok(order_ranked(request.pool, scored))
    }
}

fn baseline_rank(pool: &CandidatePool) -> Vec<RankedCandidate> {
    order_ranked(
        pool,
        pool.iter()
            .map(|candidate| (candidate.id, candidate.legacy_score)),
    )
}

/// 按「发布位置保护 → 分数降序 → 候选 ID」生成确定性排名。
pub(crate) fn order_ranked(
    pool: &CandidatePool,
    scores: impl IntoIterator<Item = (CandidateId, f64)>,
) -> Vec<RankedCandidate> {
    let mut entries: Vec<(RankedCandidate, u8)> = scores
        .into_iter()
        .filter_map(|(id, score)| {
            let candidate = pool.get(id)?;
            Some((
                RankedCandidate {
                    id,
                    score: sanitize_rank_score(score),
                },
                candidate.placement.priority(),
            ))
        })
        .collect();
    entries.sort_by(|(left, left_priority), (right, right_priority)| {
        left_priority
            .cmp(right_priority)
            .then_with(|| right.score.total_cmp(&left.score))
            .then_with(|| left.id.cmp(&right.id))
    });
    entries.into_iter().map(|(ranked, _)| ranked).collect()
}

fn sanitize_rank_score(score: f64) -> f64 {
    if score.is_finite() {
        score
    } else {
        f64::NEG_INFINITY
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::candidate::{Candidate, InputCoverage, PoolRevision, Source};
    use crate::features::{FEATURE_SCHEMA_VERSION, Feature, FeatureVector, extract_fast_features};
    use crate::policy::Placement;
    use crate::publish::{PublishPolicy, PublishRequest, publish};

    fn fixture_ensemble() -> TreeEnsemble {
        TreeEnsemble::from_trees(
            vec![
                DecisionTree::new(vec![
                    TreeNode::internal(62, 0.5, true, 1, 2),
                    TreeNode::leaf(-0.5),
                    TreeNode::leaf(1.25),
                ]),
                DecisionTree::new(vec![
                    TreeNode::internal(100, 0.25, false, 1, 2),
                    TreeNode::leaf(0.125),
                    TreeNode::leaf(-1.5),
                ]),
            ],
            2,
            MAX_FEATURES as u16,
        )
        .expect("fixture ensemble")
    }

    fn feature(value: f32) -> FeatureVector {
        let mut features = FeatureVector::new();
        features.set(Feature::PersonalLocalGainSaturated, Some(value));
        features
    }

    fn candidate(text: &str, score: f64) -> Candidate {
        let mut candidate = Candidate::new(text, Source::Dictionary);
        candidate.coverage = InputCoverage::whole(text.len(), text.len(), 1);
        candidate.legacy_score = score;
        candidate
    }

    #[test]
    fn compiled_ensemble_scores_bitwise_like_the_reference_walk() {
        // 夹具树只引用 62 与 100 两列,其余 146 列都不该被读取。
        let ensemble = fixture_ensemble();
        let compiled = ensemble.compile().unwrap();
        assert_eq!(compiled.active_features(), &[62u16, 100]);
        assert_eq!(compiled.active_mask().len(), 2);
        let mut slots = vec![f32::NAN; compiled.active_features().len()];
        for (personal, probability) in [
            (Some(0.9f32), Some(0.9f32)),
            (Some(0.0), Some(0.0)),
            (Some(0.6), None),
            (None, Some(0.6)),
            (None, None),
        ] {
            let mut features = FeatureVector::new();
            features.set(Feature::PersonalLocalGainSaturated, personal);
            features.set(Feature::FusionNeuralProbability, probability);
            assert_eq!(
                ensemble.score(&features).unwrap().to_bits(),
                compiled
                    .score_vector(&features, &mut slots)
                    .unwrap()
                    .to_bits()
            );
        }
    }

    #[test]
    fn encode_decode_round_trips_the_fixed_fixture() {
        let fixture = include_bytes!("../../../tools/ranking/fixtures/tiny_gbdt.bin");
        let decoded = TreeEnsemble::decode(fixture).unwrap();
        assert_eq!(decoded.encode().unwrap(), fixture);
        assert_eq!(decoded.max_depth(), 2);
        assert_eq!(decoded.feature_count(), SCHEMA_V2_MAX_FEATURES as u16);
        assert_eq!(decoded.feature_schema_version(), 2);
        assert_eq!(decoded.score_mode(), ScoreMode::Absolute);
        assert_eq!(decoded.neural_residual_params(), None);

        // 新构造的模型使用当前 Schema v3;编码/解码仍逐字节稳定。
        let ensemble = fixture_ensemble();
        let encoded = ensemble.encode().unwrap();
        let round_trip = TreeEnsemble::decode(&encoded).unwrap();
        assert_eq!(round_trip, ensemble);
        assert_eq!(
            round_trip.feature_schema_version(),
            FEATURE_SCHEMA_VERSION as u16
        );
    }

    #[test]
    fn schema_v2_models_accept_schema_v3_feature_vectors() {
        let fixture = include_bytes!("../../../tools/ranking/fixtures/tiny_gbdt.bin");
        let ensemble = TreeEnsemble::decode(fixture).unwrap();
        let mut features = FeatureVector::new();
        features.set_bool(Feature::IntentChinese, true);
        assert_eq!(features.schema_version(), 3);
        assert_eq!(ensemble.score(&features).unwrap(), -0.25);
        // 反向不成立:v3 模型不能消费缺少新索引的 v2 向量。
        let v3 = fixture_ensemble();
        let v2_features = FeatureVector::with_schema_version(2);
        assert!(matches!(
            v3.score(&v2_features),
            Err(TreeEnsembleError::FeatureSchemaMismatch { .. })
        ));
    }

    #[test]
    fn scores_sum_leaf_weights_across_trees() {
        let ensemble = fixture_ensemble();
        // 第一棵:意图中文 1.0 > 0.5 → 1.25;第二棵:融合概率缺失 → default_left=false → -1.5
        let mut features = FeatureVector::new();
        features.set_bool(Feature::IntentChinese, true);
        assert_eq!(ensemble.score(&features).unwrap(), -0.25);
        // 第一棵:缺失 → default_left=true → -0.5;第二棵:0.1 <= 0.25 → 0.125
        let mut features = FeatureVector::new();
        features.set(Feature::FusionNeuralProbability, Some(0.1));
        assert_eq!(ensemble.score(&features).unwrap(), -0.375);
    }

    #[test]
    fn missing_feature_uses_default_left_not_zero() {
        let left = TreeEnsemble::from_trees(
            vec![DecisionTree::new(vec![
                TreeNode::internal(54, 0.5, true, 1, 2),
                TreeNode::leaf(-1.0),
                TreeNode::leaf(2.0),
            ])],
            1,
            128,
        )
        .unwrap();
        let right = TreeEnsemble::from_trees(
            vec![DecisionTree::new(vec![
                TreeNode::internal(54, 0.5, false, 1, 2),
                TreeNode::leaf(-1.0),
                TreeNode::leaf(2.0),
            ])],
            1,
            128,
        )
        .unwrap();
        let missing = FeatureVector::new();
        assert_eq!(left.score(&missing).unwrap(), -1.0);
        assert_eq!(right.score(&missing).unwrap(), 2.0);
        // 真零是有效值,和缺失走不同分支。
        let zero = feature(0.0);
        assert_eq!(left.score(&zero).unwrap(), -1.0);
        assert_eq!(right.score(&zero).unwrap(), -1.0);
        // NaN 即使被强行写入也按缺失路由,不 panic。
        let mut nan = FeatureVector::new();
        nan.set(Feature::PersonalLocalGainSaturated, Some(f32::NAN));
        assert_eq!(left.score(&nan).unwrap(), -1.0);
        assert_eq!(right.score(&nan).unwrap(), 2.0);
    }

    #[test]
    fn wrong_feature_schema_is_rejected() {
        let ensemble = fixture_ensemble();
        let features = FeatureVector::with_schema_version(FEATURE_SCHEMA_VERSION + 1);
        assert!(matches!(
            ensemble.score(&features),
            Err(TreeEnsembleError::FeatureSchemaMismatch { .. })
        ));
    }

    #[test]
    fn hard_limits_are_enforced() {
        let leaf = || DecisionTree::new(vec![TreeNode::leaf(0.0)]);
        let too_many = (0..=MAX_TREES).map(|_| leaf()).collect();
        assert!(matches!(
            TreeEnsemble::from_trees(too_many, 1, 128),
            Err(TreeEnsembleError::TooManyTrees { .. })
        ));
        assert!(matches!(
            TreeEnsemble::from_trees(vec![leaf()], MAX_DEPTH + 1, 128),
            Err(TreeEnsembleError::InvalidMaxDepth { .. })
        ));
        assert!(matches!(
            TreeEnsemble::from_trees(vec![leaf()], 1, (MAX_FEATURES + 1) as u16),
            Err(TreeEnsembleError::InvalidFeatureCount { .. })
        ));
        assert!(matches!(
            TreeEnsemble::from_trees(Vec::new(), 1, 128),
            Err(TreeEnsembleError::EmptyEnsemble)
        ));
    }

    #[test]
    fn tree_depth_and_structure_are_validated() {
        let mut nodes = Vec::new();
        for level in 0..7u16 {
            let internal = nodes.len() as u16;
            let left = internal + 1;
            let right = internal + 2;
            nodes.push(TreeNode::internal(0, 0.5, true, left, right));
            nodes.push(TreeNode::leaf(0.0));
            if level == 6 {
                nodes.push(TreeNode::leaf(1.0));
            }
        }
        let deep = TreeEnsemble::from_trees(vec![DecisionTree::new(nodes)], 6, 128);
        assert!(matches!(
            deep,
            Err(TreeEnsembleError::TreeDepthExceeded { depth: 7, .. })
        ));

        let reused = TreeEnsemble::from_trees(
            vec![DecisionTree::new(vec![
                TreeNode::internal(0, 0.5, true, 1, 1),
                TreeNode::leaf(0.0),
            ])],
            2,
            128,
        );
        assert!(matches!(reused, Err(TreeEnsembleError::NodeReused { .. })));

        let unreachable = TreeEnsemble::from_trees(
            vec![DecisionTree::new(vec![
                TreeNode::leaf(0.0),
                TreeNode::leaf(1.0),
            ])],
            1,
            128,
        );
        assert!(matches!(
            unreachable,
            Err(TreeEnsembleError::UnreachableNode { .. })
        ));

        let bad_child = TreeEnsemble::from_trees(
            vec![DecisionTree::new(vec![
                TreeNode::internal(0, 0.5, true, 1, 9),
                TreeNode::leaf(0.0),
            ])],
            1,
            128,
        );
        assert!(matches!(
            bad_child,
            Err(TreeEnsembleError::ChildOutOfRange { child: 9, .. })
        ));

        let bad_feature = TreeEnsemble::from_trees(
            vec![DecisionTree::new(vec![
                TreeNode::internal(128, 0.5, true, 1, 1),
                TreeNode::leaf(0.0),
            ])],
            1,
            128,
        );
        assert!(matches!(
            bad_feature,
            Err(TreeEnsembleError::FeatureIndexOutOfRange { .. })
        ));
    }

    #[test]
    fn non_finite_node_values_are_rejected() {
        for node in [
            TreeNode::internal(0, f32::NAN, true, 1, 1),
            TreeNode::leaf(f32::INFINITY),
        ] {
            let result = TreeEnsemble::from_trees(
                vec![DecisionTree::new(vec![node, TreeNode::leaf(0.0)])],
                1,
                128,
            );
            assert!(result.is_err());
        }
    }

    #[test]
    fn corrupt_bytes_are_rejected_with_clear_errors() {
        let valid = fixture_ensemble().encode().unwrap();

        let mut bad_magic = valid.clone();
        bad_magic[0] = b'X';
        assert!(matches!(
            TreeEnsemble::decode(&bad_magic),
            Err(TreeEnsembleError::BadMagic { .. })
        ));

        let mut bad_format = valid.clone();
        bad_format[4] = 99;
        assert!(matches!(
            TreeEnsemble::decode(&bad_format),
            Err(TreeEnsembleError::UnsupportedFormat { found: 99, .. })
        ));

        let mut bad_schema = valid.clone();
        bad_schema[6] = 99;
        assert!(matches!(
            TreeEnsemble::decode(&bad_schema),
            Err(TreeEnsembleError::SchemaMismatch { found: 99, .. })
        ));

        let mut bad_reserved = valid.clone();
        bad_reserved[13] = 1;
        assert!(matches!(
            TreeEnsemble::decode(&bad_reserved),
            Err(TreeEnsembleError::InvalidReserved { found: 1 })
        ));

        let mut bad_checksum = valid.clone();
        let last = bad_checksum.len() - 1;
        bad_checksum[last] ^= 0xff;
        assert!(matches!(
            TreeEnsemble::decode(&bad_checksum),
            Err(TreeEnsembleError::ChecksumMismatch { .. })
        ));

        let truncated = &valid[..HEADER_BYTES];
        assert!(matches!(
            TreeEnsemble::decode(truncated),
            Err(TreeEnsembleError::Truncated { .. })
        ));
    }

    #[test]
    fn patched_node_bytes_are_rejected() {
        let valid = fixture_ensemble().encode().unwrap();
        let node_start = HEADER_BYTES + 2;

        let mut bad_kind = valid.clone();
        bad_kind[node_start] = 9;
        fix_checksum(&mut bad_kind);
        assert!(matches!(
            TreeEnsemble::decode(&bad_kind),
            Err(TreeEnsembleError::InvalidNodeKind { kind: 9, .. })
        ));

        let mut bad_default = valid.clone();
        bad_default[node_start + 1] = 2;
        fix_checksum(&mut bad_default);
        assert!(matches!(
            TreeEnsemble::decode(&bad_default),
            Err(TreeEnsembleError::InvalidDefaultLeft { found: 2, .. })
        ));

        let mut bad_threshold = valid.clone();
        bad_threshold[node_start + 4..node_start + 8].copy_from_slice(&f32::NAN.to_le_bytes());
        fix_checksum(&mut bad_threshold);
        assert!(matches!(
            TreeEnsemble::decode(&bad_threshold),
            Err(TreeEnsembleError::NonFiniteThreshold { .. })
        ));

        let mut bad_weight = valid.clone();
        // 第一棵树的第一个叶节点从 node_start + 16 开始。
        let leaf_start = node_start + NODE_BYTES;
        bad_weight[leaf_start + 12..leaf_start + 16].copy_from_slice(&f32::INFINITY.to_le_bytes());
        fix_checksum(&mut bad_weight);
        assert!(matches!(
            TreeEnsemble::decode(&bad_weight),
            Err(TreeEnsembleError::NonFiniteWeight { .. })
        ));
    }

    fn fix_checksum(bytes: &mut [u8]) {
        let data_len = bytes.len() - 4;
        let checksum = fnv1a_32(&bytes[..data_len]);
        bytes[data_len..].copy_from_slice(&checksum.to_le_bytes());
    }

    fn pool() -> CandidatePool {
        CandidatePool::with_candidates(
            PoolRevision(1),
            [
                candidate("低分", 1.0),
                candidate("高分", 3.0),
                candidate("中分", 2.0),
            ],
        )
    }

    #[test]
    fn baseline_fallback_is_deterministic_and_respects_pinned() {
        let mut pool = pool();
        let ranker = FastRanker::baseline();
        let context = SurroundingContext::default();
        let request = FastRankRequest::new(&pool, &context);
        let first = ranker.rank(request);
        let second = ranker.rank(request);
        assert_eq!(first, second);
        assert_eq!(
            first.iter().map(|ranked| ranked.id).collect::<Vec<_>>(),
            [CandidateId(1), CandidateId(2), CandidateId(0)]
        );

        // 人工置顶候选基础分最低,但排序键仍把它放在最前;发布器也会保护它。
        let mut pinned = pool.get(CandidateId(0)).unwrap().clone();
        pinned.placement = Placement::Pinned;
        pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [
                pinned,
                pool.get(CandidateId(1)).unwrap().clone(),
                pool.get(CandidateId(2)).unwrap().clone(),
            ],
        );
        let request = FastRankRequest::new(&pool, &context);
        let ranked = ranker.rank(request);
        assert_eq!(ranked[0].id, CandidateId(0));
        let publication = publish(PublishRequest {
            pool: &pool,
            ranked: &ranked,
            page_size: 3,
            policy: &PublishPolicy::default(),
        });
        assert_eq!(publication.ids[0], CandidateId(0));
    }

    #[test]
    fn model_ranking_uses_features_and_falls_back_on_bad_scores() {
        // 基础分 > 1.5 走右叶 1.0,否则走左叶 -1.0。
        let model = TreeEnsemble::from_trees(
            vec![DecisionTree::new(vec![
                TreeNode::internal(98, 1.5, true, 1, 2),
                TreeNode::leaf(-1.0),
                TreeNode::leaf(1.0),
            ])],
            1,
            128,
        )
        .unwrap();
        let ranker = FastRanker::with_model(model).unwrap();
        let pool = pool();
        let context = SurroundingContext::default();
        let ranked = ranker.rank(FastRankRequest::new(&pool, &context));
        assert_eq!(
            ranked.iter().map(|ranked| ranked.id).collect::<Vec<_>>(),
            [CandidateId(1), CandidateId(2), CandidateId(0)]
        );
        assert_eq!(ranked[0].score, 1.0);
        assert_eq!(ranked[2].score, -1.0);
    }

    #[test]
    fn overflowing_model_score_falls_back_instead_of_publishing_infinity() {
        let trees: Vec<DecisionTree> = (0..MAX_TREES)
            .map(|_| DecisionTree::new(vec![TreeNode::leaf(f32::MAX)]))
            .collect();
        let model = TreeEnsemble::from_trees(trees, 1, 128).unwrap();
        let ranker = FastRanker::with_model(model).unwrap();
        let pool = pool();
        let context = SurroundingContext::default();
        let request = FastRankRequest::new(&pool, &context);
        assert!(matches!(
            ranker.rank_checked(request),
            Err(TreeEnsembleError::NonFiniteScore { .. })
        ));
        let ranked = ranker.rank(request);
        assert_eq!(
            ranked.iter().map(|ranked| ranked.id).collect::<Vec<_>>(),
            [CandidateId(1), CandidateId(2), CandidateId(0)]
        );
        assert_eq!(ranked[0].score, 3.0);
    }

    #[test]
    fn non_finite_base_scores_sort_last_without_panicking() {
        let pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [candidate("坏分", f64::NAN), candidate("好分", 1.0)],
        );
        let context = SurroundingContext::default();
        let ranked = FastRanker::baseline().rank(FastRankRequest::new(&pool, &context));
        assert_eq!(ranked[0].id, CandidateId(1));
        assert_eq!(ranked[1].id, CandidateId(0));
        assert_eq!(ranked[1].score, f64::NEG_INFINITY);
    }

    #[test]
    fn ranking_is_stable_for_equal_scores() {
        let pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [
                candidate("甲", 1.0),
                candidate("乙", 1.0),
                candidate("丙", 1.0),
            ],
        );
        let context = SurroundingContext::default();
        let ranked = FastRanker::baseline().rank(FastRankRequest::new(&pool, &context));
        assert_eq!(
            ranked.iter().map(|ranked| ranked.id).collect::<Vec<_>>(),
            [CandidateId(0), CandidateId(1), CandidateId(2)]
        );
        let features = extract_fast_features(&FastFeatureInput::new(
            pool.get(CandidateId(0)).unwrap(),
            &context,
        ));
        assert!(features.is_present(Feature::BaseScore));
    }

    fn neural_residual_model(params: NeuralResidualParams) -> TreeEnsemble {
        TreeEnsemble::from_trees_neural_residual(
            vec![DecisionTree::new(vec![
                TreeNode::internal(98, 1.5, true, 1, 2),
                TreeNode::leaf(100.0),
                TreeNode::leaf(-100.0),
            ])],
            1,
            MAX_FEATURES as u16,
            params,
        )
        .unwrap()
    }

    #[test]
    fn neural_residual_format_v3_round_trips_with_parameter_block() {
        let params = NeuralResidualParams {
            alpha: 0.75,
            lambda: 0.5,
            clamp: 2.0,
        };
        let model = neural_residual_model(params);
        assert_eq!(model.score_mode(), ScoreMode::NeuralResidual);
        assert_eq!(model.neural_residual_params(), Some(params));
        let bytes = model.encode().unwrap();
        assert_eq!(
            u16::from_le_bytes([bytes[4], bytes[5]]),
            MODEL_FORMAT_VERSION_NEURAL_RESIDUAL
        );
        assert_eq!(
            u16::from_le_bytes([bytes[6], bytes[7]]),
            FEATURE_SCHEMA_VERSION as u16
        );
        // 参数块紧跟 14 字节固定头。
        assert_eq!(
            f32::from_le_bytes(bytes[HEADER_BYTES..HEADER_BYTES + 4].try_into().unwrap()),
            params.alpha
        );
        assert_eq!(
            f32::from_le_bytes(
                bytes[HEADER_BYTES + 4..HEADER_BYTES + 8]
                    .try_into()
                    .unwrap()
            ),
            params.lambda
        );
        assert_eq!(
            f32::from_le_bytes(
                bytes[HEADER_BYTES + 8..HEADER_BYTES + 12]
                    .try_into()
                    .unwrap()
            ),
            params.clamp
        );
        let decoded = TreeEnsemble::decode(&bytes).unwrap();
        assert_eq!(decoded, model);
        assert_eq!(decoded.encode().unwrap(), bytes);

        let mut corrupt = bytes.clone();
        let last = corrupt.len() - 1;
        corrupt[last] ^= 0xff;
        assert!(matches!(
            TreeEnsemble::decode(&corrupt),
            Err(TreeEnsembleError::ChecksumMismatch { .. })
        ));

        let mut corrupt_param = bytes.clone();
        corrupt_param[HEADER_BYTES..HEADER_BYTES + 4].copy_from_slice(&f32::NAN.to_le_bytes());
        fix_checksum(&mut corrupt_param);
        assert!(matches!(
            TreeEnsemble::decode(&corrupt_param),
            Err(TreeEnsembleError::InvalidNeuralResidualParams { .. })
        ));
    }

    #[test]
    fn neural_residual_rejects_invalid_and_missing_parameters() {
        for params in [
            NeuralResidualParams {
                alpha: -0.1,
                lambda: 0.5,
                clamp: 2.0,
            },
            NeuralResidualParams {
                alpha: f32::NAN,
                lambda: 0.5,
                clamp: 2.0,
            },
            NeuralResidualParams {
                alpha: 0.5,
                lambda: 4.1,
                clamp: 2.0,
            },
            NeuralResidualParams {
                alpha: 0.5,
                lambda: 0.5,
                clamp: 0.0,
            },
            NeuralResidualParams {
                alpha: 0.5,
                lambda: 0.5,
                clamp: 16.1,
            },
        ] {
            let result = TreeEnsemble::from_trees_neural_residual(
                vec![DecisionTree::new(vec![TreeNode::leaf(0.0)])],
                1,
                128,
                params,
            );
            assert!(matches!(
                result,
                Err(TreeEnsembleError::InvalidNeuralResidualParams { .. })
            ));
        }
    }

    #[test]
    fn residual_mode_round_trips_and_clamps_correction_over_base_score() {
        let model = TreeEnsemble::from_trees_residual(
            vec![DecisionTree::new(vec![
                TreeNode::internal(98, 1.5, true, 1, 2),
                TreeNode::leaf(100.0),
                TreeNode::leaf(-100.0),
            ])],
            1,
            MAX_FEATURES as u16,
        )
        .unwrap();
        assert_eq!(model.score_mode(), ScoreMode::Residual);
        let bytes = model.encode().unwrap();
        let decoded = TreeEnsemble::decode(&bytes).unwrap();
        assert_eq!(decoded, model);
        assert_eq!(decoded.score_mode(), ScoreMode::Residual);

        let ranker = FastRanker::with_model(decoded).unwrap();
        let pool = CandidatePool::with_candidates(
            PoolRevision(1),
            [candidate("低", 1.0), candidate("高", 20.0)],
        );
        let context = SurroundingContext::default();
        let ranked = ranker.rank(FastRankRequest::new(&pool, &context));
        // 高基础分 20 + (-8.0) = 12.0 > 低基础分 1 + (+8.0) = 9.0, 极端残差被钳位保护。
        assert_eq!(ranked[0].id, CandidateId(1));
        assert_eq!(ranked[0].score, 20.0 - RESIDUAL_SCORE_CLAMP);
        assert_eq!(ranked[1].id, CandidateId(0));
        assert_eq!(ranked[1].score, 1.0 + RESIDUAL_SCORE_CLAMP);
    }
}
