//! Stage M1:紧凑型双向 Transformer 编码器运行时。
//!
//! Phase 8 的 [`crate::BidirectionalScorer`] 是哈希特征 + 线性判别(`LYBD` v1):
//! 它证明双向/意图信号能接进同一套预算与证据契约,但特征桶本身不携带位置交互,
//! 右文只能通过哈希桶均值影响候选。本模块补上真正的编码器:一个 Pre-LN、
//! **全双向、无因果掩码**的小型 Transformer,权重直接从 Safetensors 读取,
//! 复用 [`crate::lm::weights::Weights`] 的 F32 / I8 逐行量化 / W4 解析与
//! [`crate::lm::math`] 的 AVX2 矩阵内核,不引入新的运行时依赖。
//!
//! # 文件格式
//!
//! `__metadata__` 三项:
//!
//! * `format` 必须是 [`FORMAT`](v1)、[`FORMAT_V2`](v2) 或 [`FORMAT_V3`](v3);
//! * `config` 是 [`BidirectionalConfig`] 的 JSON;
//! * `vocab` 是 `Vec<String>`,长度等于 `config.vocab`,与
//!   `rerank-unified.safetensors` 同口径:单字符条目构成 `char → id` 映射,
//!   `<unk>` 固定为 1。
//!
//! 张量名与形状见 [`BidirectionalTransformer::load`] 的实现;矩阵张量可以是
//! `F32`、`I8`(每输出行一个 `scale`)或 `int4`(由 `Weights::parse` 展开成
//! `Quantized4`),其余张量必须是 `F32`。
//!
//! # 前向
//!
//! ```text
//! [CLS] 左文(segment 1) [MASK] 右文(segment 2) [SEP] 击键串(segment 3)
//! ```
//!
//! 每个位置加上 `pos[p]` 与 `segment[seg]`,`[CLS]` / `[MASK]` 另加
//! `intent[edit_intent.index()]`;`n_layer` 层 Pre-LN 全双向自注意力 + GELU-tanh
//! FFN;末层归一化作用到 `[CLS]`、`[MASK]` 与两侧边界位置。
//!
//! 上下文每键只编码一次,`h_cloze` / `h_l` / `h_r` 也随之只投影一次;逐候选只做
//! 少量点积与一次 `4 * n_embd → n_embd → 1` 的小 MLP。
//!
//! v2 额外带一组候选内相邻字投影 `cand_bi_proj`,把候选里每对相邻字
//! `p = bi_proj(token[j])`、`nxt = token[j + 1]` 的二元流畅度
//! `dot(p, nxt)` 与逐维乘积平均后拼进候选特征,MLP 输入因此是
//! `5 * n_embd`;同请求内每个唯一字符的 `bi_proj` 只算一次。v1 的布局、
//! 数值路径与文件完全不变。
//!
//! v3 是共享上下文局部交叉编码器:上下文序列的末层归一化扩展到**全部**位置,
//! 每键只投影一次 `K_ctx` / `V_ctx`;候选字符经 `cand_q_proj` 投影并按唯一
//! token 缓存,加局部位置后做 3-tap(前/自/后)混合与 LayerNorm,再逐字对
//! 全部上下文做 Cross-Attention,最后把 `cross_mul` / `cross_ctx` /
//! `cross_dot` 接在 v2 的 `5 * n_embd` 特征之后。v3 的 MLP 输入宽度是
//! `5 * n_embd + 2 * d_cross + 1`。窗口从配置读取(v3 训练默认
//! `64 / 24 / 32`,`d_cross = 64`),v1/v2 缺省值仍是原来的 `32 / 24 / 24`,
//! 因此旧文件逐位不变。
//!
//! # 绝不冒充 AR
//!
//! 证据只填 `bidirectional_logit`、`intent_logits`、`confidence` 与
//! `known_ratio`;`candidate_logp_sum`、`right_logp_sum` 永远是 `None`。
//! 双向分必须经 [`lueying_ranking::ModelEvidence::bidirectional_probability`]
//! 的**独立**校准器解释,不能当成 AR 对数概率使用。

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use lueying_ranking::{
    CompletionStatus, EditIntent, ModelCapabilities, ModelEvidence, ScoreBatch, ScoreCandidate,
    ScoreRequest,
};

use crate::lm::ModelError;
use crate::lm::math::{
    LinearScratch, Matrix, dequant4_row_slice, dot, gelu_tanh, layer_norm_into, linear_into,
};
use crate::lm::weights::{Tensor, Weights};
use crate::scorer::{trie_add, trie_cost};

/// `__metadata__["format"]` 的 v1 固定值。任何布局变化都必须改这个名字。
pub const FORMAT: &str = "lueying-bidirectional-transformer-v1";

/// `__metadata__["format"]` 的 v2 固定值:在 v1 之上追加候选内相邻字二元项。
pub const FORMAT_V2: &str = "lueying-bidirectional-transformer-v2";

/// `__metadata__["format"]` 的 v3 固定值:在 v2 之上追加共享上下文局部交叉编码器。
pub const FORMAT_V3: &str = "lueying-bidirectional-transformer-v3";

/// 文件布局版本。v1 的候选 MLP 输入是 `4 * n_embd`,v2 是 `5 * n_embd`,
/// v3 是 `5 * n_embd + 2 * d_cross + 1`。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum Version {
    V1,
    V2,
    V3,
}

/// 词表外的字固定用 `<unk>`。
const UNK: u32 = 1;

/// `special.weight` 的行下标,顺序与文件格式绑定,不得重排。
const SPECIAL_CLS: usize = 0;
const SPECIAL_MASK: usize = 1;
const SPECIAL_SEP: usize = 2;
const SPECIAL_EMPTY_LEFT: usize = 3;
const SPECIAL_EMPTY_RIGHT: usize = 4;
const SPECIAL_UNKNOWN_LEFT: usize = 5;
const SPECIAL_UNKNOWN_RIGHT: usize = 6;

/// `special.weight` 的行数(含一个保留槽)。
const SPECIAL_ROWS: usize = 8;

/// `segment.weight` 的行下标。
const SEGMENT_SPECIAL: usize = 0;
const SEGMENT_LEFT: usize = 1;
const SEGMENT_RIGHT: usize = 2;
const SEGMENT_INPUT: usize = 3;

/// `segment.weight` 的行数。
const SEGMENT_ROWS: usize = 4;

/// 意图四分类的类别数,顺序由 [`EditIntent::index`] 固定。
const INTENT_CLASSES: usize = 4;

/// v1/v2 的缺省窗口:左文取末尾,右文与击键串取开头。
///
/// 这些值同时是 [`BidirectionalConfig`] 新字段的 serde 缺省值:旧文件的
/// `config` JSON 没有这些键,反序列化后仍是原来的窗口,数值路径逐位不变。
const DEFAULT_LEFT_WINDOW: usize = 32;
const DEFAULT_RIGHT_WINDOW: usize = 24;
const DEFAULT_INPUT_WINDOW: usize = 24;

const fn default_left_window() -> usize {
    DEFAULT_LEFT_WINDOW
}

const fn default_right_window() -> usize {
    DEFAULT_RIGHT_WINDOW
}

const fn default_input_window() -> usize {
    DEFAULT_INPUT_WINDOW
}

const fn default_d_cross() -> usize {
    0
}

/// 几何边界。超出任何一条都说明文件不是这个运行时能加载的模型。
///
/// 这些上限是 Stage M1 规格钉死的装机边界:上限覆盖 12 层 / 512 维的完整夹具,
/// 又小到让所有维度乘积在 `usize` 里安全,后续形状校验不需要再逐个检查溢出。
const VOCAB_RANGE: std::ops::RangeInclusive<usize> = 1..=65_536;
const LAYER_RANGE: std::ops::RangeInclusive<usize> = 1..=12;
const HEAD_RANGE: std::ops::RangeInclusive<usize> = 1..=16;
const EMBED_RANGE: std::ops::RangeInclusive<usize> = 16..=512;
const FEED_RANGE: std::ops::RangeInclusive<usize> = 16..=2_048;
const CONTEXT_RANGE: std::ops::RangeInclusive<usize> = 8..=256;
const CANDIDATE_RANGE: std::ops::RangeInclusive<usize> = 2..=32;
/// v3 交叉编码器的投影宽度;`0` 保留给 v1/v2。
const CROSS_RANGE: std::ops::RangeInclusive<usize> = 16..=128;

/// 模型几何。字段名与 `__metadata__["config"]` 的 JSON 一一对应。
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Deserialize, serde::Serialize)]
pub struct BidirectionalConfig {
    /// 词表条目数。
    pub vocab: usize,
    /// Pre-LN 编码器层数。
    pub n_layer: usize,
    /// 注意力头数。
    pub n_head: usize,
    /// 隐藏维度,必须能被 `n_head` 整除。
    pub n_embd: usize,
    /// FFN 中间维度。
    pub d_ff: usize,
    /// 上下文序列上限(含 `[CLS]` / `[MASK]` / `[SEP]`)。
    pub max_context_len: usize,
    /// 单条候选的字符上限。
    pub max_cand_len: usize,
    /// 左文窗口(取末尾)。v1/v2 文件缺省为 32。
    #[serde(default = "default_left_window")]
    pub left_window: usize,
    /// 右文窗口(取开头)。v1/v2 文件缺省为 24。
    #[serde(default = "default_right_window")]
    pub right_window: usize,
    /// 击键串窗口(取开头)。v1/v2 文件缺省为 24。
    #[serde(default = "default_input_window")]
    pub input_window: usize,
    /// v3 交叉投影宽度;`0` 表示 v1/v2 布局。
    #[serde(default = "default_d_cross")]
    pub d_cross: usize,
}

impl BidirectionalConfig {
    /// 严格几何校验。所有边界都在解析张量之前生效,后续乘法因此不会溢出。
    fn check(&self) -> Result<(), ModelError> {
        let geometry = |message: String| Err(ModelError::Geometry(message));
        if !VOCAB_RANGE.contains(&self.vocab) {
            return geometry(format!("vocab {} is out of range", self.vocab));
        }
        if !LAYER_RANGE.contains(&self.n_layer) {
            return geometry(format!("n_layer {} is out of range", self.n_layer));
        }
        if !HEAD_RANGE.contains(&self.n_head) {
            return geometry(format!("n_head {} is out of range", self.n_head));
        }
        if !EMBED_RANGE.contains(&self.n_embd) {
            return geometry(format!("n_embd {} is out of range", self.n_embd));
        }
        if !self.n_embd.is_multiple_of(self.n_head) {
            return geometry(format!(
                "{} channels do not divide into {} heads",
                self.n_embd, self.n_head
            ));
        }
        if !FEED_RANGE.contains(&self.d_ff) {
            return geometry(format!("d_ff {} is out of range", self.d_ff));
        }
        if !CONTEXT_RANGE.contains(&self.max_context_len) {
            return geometry(format!(
                "max_context_len {} is out of range",
                self.max_context_len
            ));
        }
        if !CANDIDATE_RANGE.contains(&self.max_cand_len) {
            return geometry(format!(
                "max_cand_len {} is out of range",
                self.max_cand_len
            ));
        }
        for (name, value) in [
            ("left_window", self.left_window),
            ("right_window", self.right_window),
            ("input_window", self.input_window),
        ] {
            // 0 会让 `encode_key` 的「已知非空一侧必有 token」契约失效。
            if value == 0 {
                return geometry(format!("{name} must be positive"));
            }
        }
        if self.d_cross != 0 && !CROSS_RANGE.contains(&self.d_cross) {
            return geometry(format!("d_cross {} is out of range", self.d_cross));
        }
        // v3 的几何契约:三个窗口加 4 个特殊位置必须装进上下文。v1/v2 的
        // `d_cross` 缺省为 0,不执行这条新约束,旧文件的几何校验逐字不变。
        if self.d_cross != 0 {
            let required = self.left_window + self.right_window + self.input_window + 4;
            if self.max_context_len < required {
                return geometry(format!(
                    "max_context_len {} cannot hold windows {required}",
                    self.max_context_len
                ));
            }
        }
        Ok(())
    }

    /// 每个注意力头的维度。
    const fn head_dim(&self) -> usize {
        self.n_embd / self.n_head
    }
}

/// 一层 Pre-LN 编码器。字段与文件里的张量名一一对应。
struct Block {
    ln1_weight: Vec<f32>,
    ln1_bias: Vec<f32>,
    qkv_weight: Matrix,
    qkv_bias: Vec<f32>,
    proj_weight: Matrix,
    proj_bias: Vec<f32>,
    ln2_weight: Vec<f32>,
    ln2_bias: Vec<f32>,
    fc_weight: Matrix,
    fc_bias: Vec<f32>,
    out_weight: Matrix,
    out_bias: Vec<f32>,
}

/// 一个键的上下文编码结果:三个边界向量、三个预投影评分向量与意图 logits。
///
/// 每键只算一次,逐候选评分直接复用。
struct KeyEncoding {
    /// `[MASK]` 位置的末层归一化向量;v1/v2 直接用于 `feat` 交互项。
    mask: Vec<f32>,
    left_edge: Vec<f32>,
    right_edge: Vec<f32>,
    /// `cloze_proj(h_mask)`。每键只投影一次,逐候选复用;v3 的 `feat`
    /// 前三段按 v3 规格改用投影后的 `cloze` / `left` / `right`。
    cloze: Vec<f32>,
    /// `left_proj(h_left_edge)`。
    left: Vec<f32>,
    /// `right_proj(h_right_edge)`。
    right: Vec<f32>,
    intent_logits: [f32; 4],
    /// v3 的共享上下文 K/V bank;v1/v2 为 `None`。
    cross: Option<ContextBank>,
}

/// v3 每个键只算一次的上下文投影。
///
/// `k` / `v` 都是 `[S, d_cross]` 行主序,`len` 是真实序列长度。
struct ContextBank {
    k: Vec<f32>,
    v: Vec<f32>,
    len: usize,
}

/// v3 的交叉编码器权重。所有矩阵都支持 F32 / I8 逐行量化。
struct CrossEncoder {
    ctx_k_proj_weight: Matrix,
    ctx_k_proj_bias: Vec<f32>,
    ctx_v_proj_weight: Matrix,
    ctx_v_proj_bias: Vec<f32>,
    cand_q_proj_weight: Matrix,
    cand_q_proj_bias: Vec<f32>,
    conv_prev_weight: Matrix,
    conv_self_weight: Matrix,
    conv_next_weight: Matrix,
    conv_bias: Vec<f32>,
    cross_ln_weight: Vec<f32>,
    cross_ln_bias: Vec<f32>,
    /// `[max_cand_len, d_cross]` 的候选局部位置向量。
    cand_pos: Vec<f32>,
}

/// 序列里的一个位置:真实字符走 `token.weight`,占位符走 `special.weight`。
#[derive(Clone, Copy)]
enum Piece {
    Token(u32),
    Special(usize),
}

/// 可复用的前向工作区。模型权重只读,工作区随评分服务走。
#[derive(Default)]
struct ForwardScratch {
    normalized: Vec<f32>,
    qkv: Vec<f32>,
    attended: Vec<f32>,
    projected: Vec<f32>,
    feed: Vec<f32>,
    scores: Vec<f32>,
    kernel: LinearScratch,
}

/// 可复用的候选工作区。
#[derive(Default)]
struct CandidateScratch {
    row: Vec<f32>,
    first: Vec<f32>,
    last: Vec<f32>,
    mean: Vec<f32>,
    feature: Vec<f32>,
    projected: Vec<f32>,
    /// 当前候选的 token id,复用缓冲避免逐候选分配。
    chars: Vec<u32>,
    /// v2 候选内相邻字投影缓存:同一请求内每个唯一 token id 只做一次矩阵乘。
    bi_cache: HashMap<u32, Vec<f32>>,
    bi_row: Vec<f32>,
    bi: Vec<f32>,
    /// v3 唯一字符投影缓存与逐候选 cross 缓冲。
    q_cache: HashMap<u32, Vec<f32>>,
    q_row: Vec<f32>,
    q_char: Vec<f32>,
    cross_x: Vec<f32>,
    cross_acc: Vec<f32>,
    cross_linear: Vec<f32>,
    cross_local: Vec<f32>,
    cross_h: Vec<f32>,
    cross_ctx: Vec<f32>,
    cross_mul: Vec<f32>,
    cross_ctx_sum: Vec<f32>,
    cross_scores: Vec<f32>,
    zero_bias: Vec<f32>,
    kernel: LinearScratch,
}

/// 紧凑型双向 Transformer 编码器。权重只读,克隆只增加引用计数。
pub struct BidirectionalTransformer {
    config: BidirectionalConfig,
    index: HashMap<char, u32>,
    token: Matrix,
    special: Vec<f32>,
    segment: Vec<f32>,
    intent: Vec<f32>,
    pos: Vec<f32>,
    cand_pos: Vec<f32>,
    blocks: Vec<Block>,
    final_ln_weight: Vec<f32>,
    final_ln_bias: Vec<f32>,
    intent_head_weight: Matrix,
    intent_head_bias: Vec<f32>,
    cloze_proj_weight: Matrix,
    cloze_proj_bias: Vec<f32>,
    left_proj_weight: Matrix,
    left_proj_bias: Vec<f32>,
    right_proj_weight: Matrix,
    right_proj_bias: Vec<f32>,
    /// v2 才存在;v1 为 `None`,几何校验严格按版本执行。
    cand_bi_proj_weight: Option<Matrix>,
    cand_bi_proj_bias: Option<Vec<f32>>,
    /// v3 的共享上下文局部交叉编码器;v1/v2 为 `None`。
    cross: Option<CrossEncoder>,
    cand_fc1_weight: Matrix,
    cand_fc1_bias: Vec<f32>,
    cand_fc2_weight: Vec<f32>,
    cand_fc2_bias: Vec<f32>,
    version: Version,
    attribution: String,
    license: String,
}

impl std::fmt::Debug for BidirectionalTransformer {
    /// 只打印几何与来源,不打印权重:权重有几十万个值,打印出来既看不清也没用。
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BidirectionalTransformer")
            .field("config", &self.config)
            .field("attribution", &self.attribution)
            .finish()
    }
}

impl BidirectionalTransformer {
    /// 从 Safetensors 字节加载并校验。任何元数据、几何或张量问题都立即拒绝。
    pub fn load(bytes: &[u8]) -> Result<Self, ModelError> {
        Self::load_weights(Weights::parse(bytes)?)
    }

    fn load_weights(mut weights: Weights) -> Result<Self, ModelError> {
        let format = weights.metadata("format")?;
        let version = match format {
            FORMAT => Version::V1,
            FORMAT_V2 => Version::V2,
            FORMAT_V3 => Version::V3,
            other => {
                return Err(ModelError::Header(format!(
                    "format {other} is neither {FORMAT}, {FORMAT_V2} nor {FORMAT_V3}"
                )));
            }
        };
        let config: BidirectionalConfig = serde_json::from_str(weights.metadata("config")?)
            .map_err(|error| ModelError::Header(error.to_string()))?;
        config.check()?;
        match version {
            Version::V3 if config.d_cross == 0 => {
                return Err(ModelError::Header(
                    "v3 requires a positive d_cross".to_owned(),
                ));
            }
            Version::V1 | Version::V2 if config.d_cross != 0 => {
                return Err(ModelError::Header(format!(
                    "{format} must not declare d_cross {}",
                    config.d_cross
                )));
            }
            _ => {}
        }

        let vocabulary: Vec<String> = serde_json::from_str(weights.metadata("vocab")?)
            .map_err(|error| ModelError::Header(error.to_string()))?;
        if vocabulary.len() != config.vocab {
            return Err(ModelError::Geometry(format!(
                "vocabulary holds {} tokens but the configuration says {}",
                vocabulary.len(),
                config.vocab
            )));
        }
        let index: HashMap<char, u32> = vocabulary
            .iter()
            .enumerate()
            .filter_map(|(id, token)| {
                let mut chars = token.chars();
                match (chars.next(), chars.next()) {
                    // `<pad>` / `<unk>` 这类保留词按常量寻址,不参与字符映射。
                    (Some(ch), None) => Some((ch, id as u32)),
                    _ => None,
                }
            })
            .collect();

        let attribution = weights
            .metadata("attribution")
            .unwrap_or_default()
            .to_owned();
        let license = weights.metadata("license").unwrap_or_default().to_owned();

        // v2/v3 共用候选内相邻字投影;v1 文件里即使带有这些张量也不参与评分。
        let (cand_bi_proj_weight, cand_bi_proj_bias) = if version != Version::V1 {
            (
                Some(weights.take_matrix("cand_bi_proj.weight")?),
                Some(finite(
                    "cand_bi_proj.bias",
                    weights.take("cand_bi_proj.bias")?,
                )?),
            )
        } else {
            (None, None)
        };

        let cross = if version == Version::V3 {
            Some(CrossEncoder {
                ctx_k_proj_weight: weights.take_matrix("ctx_k_proj.weight")?,
                ctx_k_proj_bias: finite("ctx_k_proj.bias", weights.take("ctx_k_proj.bias")?)?,
                ctx_v_proj_weight: weights.take_matrix("ctx_v_proj.weight")?,
                ctx_v_proj_bias: finite("ctx_v_proj.bias", weights.take("ctx_v_proj.bias")?)?,
                cand_q_proj_weight: weights.take_matrix("cand_q_proj.weight")?,
                cand_q_proj_bias: finite("cand_q_proj.bias", weights.take("cand_q_proj.bias")?)?,
                conv_prev_weight: weights.take_matrix("cand_conv_prev.weight")?,
                conv_self_weight: weights.take_matrix("cand_conv_self.weight")?,
                conv_next_weight: weights.take_matrix("cand_conv_next.weight")?,
                conv_bias: finite("cand_conv.bias", weights.take("cand_conv.bias")?)?,
                cross_ln_weight: finite(
                    "cand_cross_ln.weight",
                    weights.take("cand_cross_ln.weight")?,
                )?,
                cross_ln_bias: finite("cand_cross_ln.bias", weights.take("cand_cross_ln.bias")?)?,
                cand_pos: finite(
                    "cand_cross_pos.weight",
                    weights.take("cand_cross_pos.weight")?,
                )?,
            })
        } else {
            None
        };

        let mut blocks = Vec::with_capacity(config.n_layer);
        for layer in 0..config.n_layer {
            let name = |suffix: &str| format!("blocks.{layer}.{suffix}");
            blocks.push(Block {
                ln1_weight: finite(&name("ln1.weight"), weights.take(&name("ln1.weight"))?)?,
                ln1_bias: finite(&name("ln1.bias"), weights.take(&name("ln1.bias"))?)?,
                qkv_weight: weights.take_matrix(&name("qkv.weight"))?,
                qkv_bias: finite(&name("qkv.bias"), weights.take(&name("qkv.bias"))?)?,
                proj_weight: weights.take_matrix(&name("proj.weight"))?,
                proj_bias: finite(&name("proj.bias"), weights.take(&name("proj.bias"))?)?,
                ln2_weight: finite(&name("ln2.weight"), weights.take(&name("ln2.weight"))?)?,
                ln2_bias: finite(&name("ln2.bias"), weights.take(&name("ln2.bias"))?)?,
                fc_weight: weights.take_matrix(&name("fc.weight"))?,
                fc_bias: finite(&name("fc.bias"), weights.take(&name("fc.bias"))?)?,
                out_weight: weights.take_matrix(&name("out.weight"))?,
                out_bias: finite(&name("out.bias"), weights.take(&name("out.bias"))?)?,
            });
        }

        let model = Self {
            config,
            index,
            token: weights.take_matrix("token.weight")?,
            special: finite("special.weight", weights.take("special.weight")?)?,
            segment: finite("segment.weight", weights.take("segment.weight")?)?,
            intent: finite("intent.weight", weights.take("intent.weight")?)?,
            pos: finite("pos.weight", weights.take("pos.weight")?)?,
            cand_pos: finite("cand_pos.weight", weights.take("cand_pos.weight")?)?,
            blocks,
            final_ln_weight: finite("final_ln.weight", weights.take("final_ln.weight")?)?,
            final_ln_bias: finite("final_ln.bias", weights.take("final_ln.bias")?)?,
            intent_head_weight: weights.take_matrix("intent_head.weight")?,
            intent_head_bias: finite("intent_head.bias", weights.take("intent_head.bias")?)?,
            cloze_proj_weight: weights.take_matrix("cloze_proj.weight")?,
            cloze_proj_bias: finite("cloze_proj.bias", weights.take("cloze_proj.bias")?)?,
            left_proj_weight: weights.take_matrix("left_proj.weight")?,
            left_proj_bias: finite("left_proj.bias", weights.take("left_proj.bias")?)?,
            right_proj_weight: weights.take_matrix("right_proj.weight")?,
            right_proj_bias: finite("right_proj.bias", weights.take("right_proj.bias")?)?,
            cand_bi_proj_weight,
            cand_bi_proj_bias,
            cross,
            cand_fc1_weight: weights.take_matrix("cand_fc1.weight")?,
            cand_fc1_bias: finite("cand_fc1.bias", weights.take("cand_fc1.bias")?)?,
            cand_fc2_weight: finite("cand_fc2.weight", weights.take("cand_fc2.weight")?)?,
            cand_fc2_bias: finite("cand_fc2.bias", weights.take("cand_fc2.bias")?)?,
            version,
            attribution,
            license,
        };
        model.check_geometry()?;
        Ok(model)
    }

    /// 模型几何。
    pub const fn config(&self) -> BidirectionalConfig {
        self.config
    }

    /// 上下文序列上限(字符/位置)。
    pub const fn context_length(&self) -> usize {
        self.config.max_context_len
    }

    /// 单条候选的字符上限。
    pub const fn max_candidate_len(&self) -> usize {
        self.config.max_cand_len
    }

    /// 词表条目数。
    pub const fn vocabulary_len(&self) -> usize {
        self.config.vocab
    }

    /// 模型是否认识这个字符。
    pub fn knows(&self, ch: char) -> bool {
        self.index.contains_key(&ch)
    }

    /// 模型能读到的字占候选字数的比例。
    ///
    /// 与评分口径一致:只统计 `max_cand_len` 以内的字符。空串为 0。
    pub fn known_ratio(&self, text: &str) -> f32 {
        let mut total = 0u32;
        let mut known = 0u32;
        for ch in text.chars().take(self.config.max_cand_len) {
            total += 1;
            if self.knows(ch) {
                known += 1;
            }
        }
        if total == 0 {
            0.0
        } else {
            known as f32 / total as f32
        }
    }

    /// 候选是否至少有一个模型认识的字:空串与全未知都不可评分。
    fn scorable(&self, text: &str) -> bool {
        self.known_ratio(text) > 0.0
    }

    /// 训练语料署名。
    pub fn attribution(&self) -> &str {
        &self.attribution
    }

    /// 权重许可(SPDX)。空串表示文件没有声明。
    pub fn license(&self) -> &str {
        &self.license
    }

    /// 是否使用 v2 或更新的候选内相邻字二元项。
    const fn uses_candidate_pairs(&self) -> bool {
        matches!(self.version, Version::V2 | Version::V3)
    }

    /// 是否使用 v3 共享上下文局部交叉编码器。
    const fn uses_cross_encoder(&self) -> bool {
        matches!(self.version, Version::V3)
    }

    /// 候选 MLP 的输入宽度。
    const fn feature_width(&self) -> usize {
        let base = if self.uses_candidate_pairs() {
            5 * self.config.n_embd
        } else {
            4 * self.config.n_embd
        };
        if self.uses_cross_encoder() {
            base + 2 * self.config.d_cross + 1
        } else {
            base
        }
    }

    /// 表驱动形状校验:新增张量必须同时进表,不会因为结构体加了字段而被静默跳过。
    fn check_geometry(&self) -> Result<(), ModelError> {
        let config = self.config;
        let width = config.n_embd;
        let n_layer = config.n_layer;
        let feature_width = self.feature_width();
        if self.uses_cross_encoder() != self.cross.is_some() {
            return Err(ModelError::Geometry(
                "cross encoder presence does not match the format version".to_owned(),
            ));
        }
        let mut vectors: Vec<(String, usize, usize)> = vec![
            (
                "special.weight".into(),
                self.special.len(),
                SPECIAL_ROWS * width,
            ),
            (
                "segment.weight".into(),
                self.segment.len(),
                SEGMENT_ROWS * width,
            ),
            (
                "intent.weight".into(),
                self.intent.len(),
                INTENT_CLASSES * width,
            ),
            (
                "pos.weight".into(),
                self.pos.len(),
                config.max_context_len * width,
            ),
            (
                "cand_pos.weight".into(),
                self.cand_pos.len(),
                config.max_cand_len * width,
            ),
            ("final_ln.weight".into(), self.final_ln_weight.len(), width),
            ("final_ln.bias".into(), self.final_ln_bias.len(), width),
            (
                "intent_head.bias".into(),
                self.intent_head_bias.len(),
                INTENT_CLASSES,
            ),
            ("cloze_proj.bias".into(), self.cloze_proj_bias.len(), width),
            ("left_proj.bias".into(), self.left_proj_bias.len(), width),
            ("right_proj.bias".into(), self.right_proj_bias.len(), width),
            ("cand_fc1.bias".into(), self.cand_fc1_bias.len(), width),
            ("cand_fc2.weight".into(), self.cand_fc2_weight.len(), width),
            ("cand_fc2.bias".into(), self.cand_fc2_bias.len(), 1),
        ];
        let mut matrices: Vec<(String, &Matrix, usize, usize)> = vec![
            ("token.weight".into(), &self.token, config.vocab, width),
            (
                "intent_head.weight".into(),
                &self.intent_head_weight,
                INTENT_CLASSES,
                width,
            ),
            (
                "cloze_proj.weight".into(),
                &self.cloze_proj_weight,
                width,
                width,
            ),
            (
                "left_proj.weight".into(),
                &self.left_proj_weight,
                width,
                width,
            ),
            (
                "right_proj.weight".into(),
                &self.right_proj_weight,
                width,
                width,
            ),
            (
                "cand_fc1.weight".into(),
                &self.cand_fc1_weight,
                width,
                feature_width,
            ),
        ];
        if self.uses_candidate_pairs() {
            let weight = self.cand_bi_proj_weight.as_ref().ok_or_else(|| {
                ModelError::Geometry("v2/v3 requires cand_bi_proj.weight".to_owned())
            })?;
            let bias = self.cand_bi_proj_bias.as_ref().ok_or_else(|| {
                ModelError::Geometry("v2/v3 requires cand_bi_proj.bias".to_owned())
            })?;
            vectors.push(("cand_bi_proj.bias".into(), bias.len(), width));
            matrices.push(("cand_bi_proj.weight".into(), weight, width, width));
        }
        if let Some(cross) = &self.cross {
            let d_cross = config.d_cross;
            vectors.extend([
                (
                    "ctx_k_proj.bias".into(),
                    cross.ctx_k_proj_bias.len(),
                    d_cross,
                ),
                (
                    "ctx_v_proj.bias".into(),
                    cross.ctx_v_proj_bias.len(),
                    d_cross,
                ),
                (
                    "cand_q_proj.bias".into(),
                    cross.cand_q_proj_bias.len(),
                    d_cross,
                ),
                ("cand_conv.bias".into(), cross.conv_bias.len(), d_cross),
                (
                    "cand_cross_ln.weight".into(),
                    cross.cross_ln_weight.len(),
                    d_cross,
                ),
                (
                    "cand_cross_ln.bias".into(),
                    cross.cross_ln_bias.len(),
                    d_cross,
                ),
                (
                    "cand_cross_pos.weight".into(),
                    cross.cand_pos.len(),
                    config.max_cand_len * d_cross,
                ),
            ]);
            matrices.extend([
                (
                    "ctx_k_proj.weight".into(),
                    &cross.ctx_k_proj_weight,
                    d_cross,
                    width,
                ),
                (
                    "ctx_v_proj.weight".into(),
                    &cross.ctx_v_proj_weight,
                    d_cross,
                    width,
                ),
                (
                    "cand_q_proj.weight".into(),
                    &cross.cand_q_proj_weight,
                    d_cross,
                    width,
                ),
                (
                    "cand_conv_prev.weight".into(),
                    &cross.conv_prev_weight,
                    d_cross,
                    d_cross,
                ),
                (
                    "cand_conv_self.weight".into(),
                    &cross.conv_self_weight,
                    d_cross,
                    d_cross,
                ),
                (
                    "cand_conv_next.weight".into(),
                    &cross.conv_next_weight,
                    d_cross,
                    d_cross,
                ),
            ]);
        }
        for (layer, block) in self.blocks.iter().enumerate() {
            let name = |suffix: &str| format!("blocks.{layer}.{suffix}");
            vectors.extend([
                (name("ln1.weight"), block.ln1_weight.len(), width),
                (name("ln1.bias"), block.ln1_bias.len(), width),
                (name("qkv.bias"), block.qkv_bias.len(), 3 * width),
                (name("proj.bias"), block.proj_bias.len(), width),
                (name("ln2.weight"), block.ln2_weight.len(), width),
                (name("ln2.bias"), block.ln2_bias.len(), width),
                (name("fc.bias"), block.fc_bias.len(), config.d_ff),
                (name("out.bias"), block.out_bias.len(), width),
            ]);
            matrices.extend([
                (name("qkv.weight"), &block.qkv_weight, 3 * width, width),
                (name("proj.weight"), &block.proj_weight, width, width),
                (name("fc.weight"), &block.fc_weight, config.d_ff, width),
                (name("out.weight"), &block.out_weight, width, config.d_ff),
            ]);
        }
        if self.blocks.len() != n_layer {
            return Err(ModelError::Geometry(format!(
                "{} blocks loaded, wanted {n_layer}",
                self.blocks.len()
            )));
        }
        for (name, actual, wanted) in vectors {
            if actual != wanted {
                return Err(ModelError::Geometry(format!(
                    "{name} holds {actual}, wanted {wanted}"
                )));
            }
        }
        for (name, matrix, rows, columns) in matrices {
            if matrix.len() != rows * columns {
                return Err(ModelError::Geometry(format!(
                    "{name} holds {}, wanted {}",
                    matrix.len(),
                    rows * columns
                )));
            }
            match &matrix.inner {
                Tensor::Quantized { scales, .. } if scales.len() != rows => {
                    return Err(ModelError::Geometry(format!(
                        "{name}.scale holds {} values, wanted {rows}",
                        scales.len()
                    )));
                }
                Tensor::Quantized4 {
                    scales, group_size, ..
                } => {
                    if *group_size == 0 || !columns.is_multiple_of(*group_size) {
                        return Err(ModelError::Geometry(format!(
                            "{name} has {columns} columns, which do not group by {group_size}"
                        )));
                    }
                    let groups = columns / *group_size;
                    if scales.len() != rows * groups {
                        return Err(ModelError::Geometry(format!(
                            "{name}.int4.scales holds {}, wanted {}",
                            scales.len(),
                            rows * groups
                        )));
                    }
                }
                _ => {}
            }
        }
        Ok(())
    }

    /// 上下文序列:每个键只算一次。
    ///
    /// `left` / `right` 为 `None` 表示 [`lueying_ranking::ContextSide::Unknown`],
    /// `Some("")` 表示**确认为空**——两者在序列里用不同的占位符,不能混为一谈。
    fn encode_key(
        &self,
        left: Option<&str>,
        right: Option<&str>,
        input_raw: &str,
        intent: EditIntent,
        scratch: &mut ForwardScratch,
    ) -> KeyEncoding {
        let config = self.config;
        let width = config.n_embd;

        // 左文取末尾(离掩码最近),右文与击键串取开头(离掩码最近)。
        let mut left_tokens = match left {
            Some(text) => self.encode_window(text, config.left_window, true),
            None => Vec::new(),
        };
        let mut right_tokens = match right {
            Some(text) => self.encode_window(text, config.right_window, false),
            None => Vec::new(),
        };
        // 特殊符占 3 个位置,两侧各至少 1 个位置。左文先让位(丢最老的字符),
        // 再让右文收窄,所以边界位置始终有效。
        let left_capacity = config.max_context_len.saturating_sub(4).max(1);
        if left_tokens.len() > left_capacity {
            left_tokens.drain(..left_tokens.len() - left_capacity);
        }
        let left_slots = left_tokens.len().max(1);
        let right_capacity = config.max_context_len.saturating_sub(3 + left_slots).max(1);
        right_tokens.truncate(right_capacity);

        let left_special = match left {
            None => Some(SPECIAL_UNKNOWN_LEFT),
            Some("") => Some(SPECIAL_EMPTY_LEFT),
            Some(_) => None,
        };
        let right_special = match right {
            None => Some(SPECIAL_UNKNOWN_RIGHT),
            Some("") => Some(SPECIAL_EMPTY_RIGHT),
            Some(_) => None,
        };

        let mut pieces: Vec<Piece> = Vec::with_capacity(config.max_context_len);
        let mut segments: Vec<usize> = Vec::with_capacity(config.max_context_len);
        let mut marked: Vec<bool> = Vec::with_capacity(config.max_context_len);

        pieces.push(Piece::Special(SPECIAL_CLS));
        segments.push(SEGMENT_SPECIAL);
        marked.push(true);
        for &token in &left_tokens {
            pieces.push(Piece::Token(token));
            segments.push(SEGMENT_LEFT);
            marked.push(false);
        }
        if left_tokens.is_empty() {
            pieces.push(Piece::Special(
                left_special.expect("known non-empty left always has tokens"),
            ));
            segments.push(SEGMENT_LEFT);
            marked.push(false);
        }
        let mask_pos = pieces.len();
        pieces.push(Piece::Special(SPECIAL_MASK));
        segments.push(SEGMENT_SPECIAL);
        marked.push(true);
        for &token in &right_tokens {
            pieces.push(Piece::Token(token));
            segments.push(SEGMENT_RIGHT);
            marked.push(false);
        }
        if right_tokens.is_empty() {
            pieces.push(Piece::Special(
                right_special.expect("known non-empty right always has tokens"),
            ));
            segments.push(SEGMENT_RIGHT);
            marked.push(false);
        }
        let right_edge_pos = mask_pos + 1;
        let left_edge_pos = mask_pos - 1;
        pieces.push(Piece::Special(SPECIAL_SEP));
        segments.push(SEGMENT_SPECIAL);
        marked.push(false);

        let room = config.max_context_len - pieces.len();
        let input_tokens = self.encode_window(input_raw, config.input_window.min(room), false);
        for token in input_tokens {
            pieces.push(Piece::Token(token));
            segments.push(SEGMENT_INPUT);
            marked.push(false);
        }

        let length = pieces.len();
        let intent_row = &self.intent[intent.index() * width..(intent.index() + 1) * width];
        let mut hidden = vec![0.0; length * width];
        for (position, (piece, &segment)) in pieces.iter().zip(&segments).enumerate() {
            let row = &mut hidden[position * width..(position + 1) * width];
            let position_row = &self.pos[position * width..(position + 1) * width];
            match *piece {
                Piece::Token(id) => {
                    // 词表号来自文件,必须夹在表内;`UNK` 在极短词表里会被夹到末行。
                    let id = (id as usize).min(config.vocab - 1);
                    self.token.embed_row(id, position_row, row);
                }
                Piece::Special(index) => {
                    let special = &self.special[index * width..(index + 1) * width];
                    for (slot, &value) in row.iter_mut().zip(special) {
                        *slot = value;
                    }
                    for (slot, &value) in row.iter_mut().zip(position_row) {
                        *slot += value;
                    }
                }
            }
            let segment_row = &self.segment[segment * width..(segment + 1) * width];
            for (slot, &value) in row.iter_mut().zip(segment_row) {
                *slot += value;
            }
            if marked[position] {
                for (slot, &value) in row.iter_mut().zip(intent_row) {
                    *slot += value;
                }
            }
        }

        self.forward(&mut hidden, length, scratch);

        // v3 把末层归一化作用到整条序列,这样每个上下文 token 都有可投影的
        // `H_norm`;v1/v2 仍只归一化边界位置,路径逐位保持原样。
        let (cls, mask, left_edge, right_edge, cross) = if self.uses_cross_encoder() {
            let total = length * width;
            scratch.normalized.clear();
            scratch.normalized.resize(total, 0.0);
            layer_norm_into(
                &hidden,
                &self.final_ln_weight,
                &self.final_ln_bias,
                width,
                &mut scratch.normalized,
            );
            let row = |position: usize| {
                scratch.normalized[position * width..(position + 1) * width].to_vec()
            };
            let cls = row(0);
            let mask = row(mask_pos);
            let left_edge = row(left_edge_pos);
            let right_edge = row(right_edge_pos);

            let d_cross = config.d_cross;
            let encoder = self
                .cross
                .as_ref()
                .expect("v3 geometry check guarantees the cross encoder");
            let mut k = vec![0.0; length * d_cross];
            linear_into(
                &scratch.normalized,
                &encoder.ctx_k_proj_weight,
                &encoder.ctx_k_proj_bias,
                width,
                d_cross,
                &mut k,
                &mut scratch.kernel,
            );
            let mut v = vec![0.0; length * d_cross];
            linear_into(
                &scratch.normalized,
                &encoder.ctx_v_proj_weight,
                &encoder.ctx_v_proj_bias,
                width,
                d_cross,
                &mut v,
                &mut scratch.kernel,
            );
            (
                cls,
                mask,
                left_edge,
                right_edge,
                Some(ContextBank { k, v, len: length }),
            )
        } else {
            let mut final_row = |position: usize| {
                self.normalize(
                    &hidden[position * width..(position + 1) * width],
                    &self.final_ln_weight,
                    &self.final_ln_bias,
                    &mut scratch.normalized,
                );
                scratch.normalized.clone()
            };
            (
                final_row(0),
                final_row(mask_pos),
                final_row(left_edge_pos),
                final_row(right_edge_pos),
                None,
            )
        };

        let mut intent_logits = [0.0f32; INTENT_CLASSES];
        linear_into(
            &cls,
            &self.intent_head_weight,
            &self.intent_head_bias,
            width,
            INTENT_CLASSES,
            &mut intent_logits,
            &mut scratch.kernel,
        );

        // 三个评分投影每键只算一次:候选只做点积,不再重复矩阵乘。
        let mut cloze = vec![0.0; width];
        linear_into(
            &mask,
            &self.cloze_proj_weight,
            &self.cloze_proj_bias,
            width,
            width,
            &mut cloze,
            &mut scratch.kernel,
        );
        let mut left = vec![0.0; width];
        linear_into(
            &left_edge,
            &self.left_proj_weight,
            &self.left_proj_bias,
            width,
            width,
            &mut left,
            &mut scratch.kernel,
        );
        let mut right = vec![0.0; width];
        linear_into(
            &right_edge,
            &self.right_proj_weight,
            &self.right_proj_bias,
            width,
            width,
            &mut right,
            &mut scratch.kernel,
        );

        KeyEncoding {
            mask,
            left_edge,
            right_edge,
            cloze,
            left,
            right,
            intent_logits,
            cross,
        }
    }

    /// 把文本按窗口切成 token id。`from_end` 取末尾窗口,否则取开头窗口。
    fn encode_window(&self, text: &str, window: usize, from_end: bool) -> Vec<u32> {
        let total = text.chars().count();
        let skip = if from_end {
            total.saturating_sub(window)
        } else {
            0
        };
        text.chars()
            .skip(skip)
            .take(window)
            .map(|ch| self.index.get(&ch).copied().unwrap_or(UNK))
            .collect()
    }

    /// `n_layer` 层 Pre-LN 全双向编码器(无因果掩码)。
    fn forward(&self, hidden: &mut [f32], length: usize, scratch: &mut ForwardScratch) {
        let width = self.config.n_embd;
        let d_ff = self.config.d_ff;
        for block in &self.blocks {
            self.normalize(
                hidden,
                &block.ln1_weight,
                &block.ln1_bias,
                &mut scratch.normalized,
            );
            scratch.qkv.clear();
            scratch.qkv.resize(length * 3 * width, 0.0);
            linear_into(
                &scratch.normalized,
                &block.qkv_weight,
                &block.qkv_bias,
                width,
                3 * width,
                &mut scratch.qkv,
                &mut scratch.kernel,
            );
            scratch.attended.clear();
            scratch.attended.resize(length * width, 0.0);
            self.attention(
                &scratch.qkv,
                length,
                &mut scratch.attended,
                &mut scratch.scores,
            );
            scratch.projected.clear();
            scratch.projected.resize(length * width, 0.0);
            linear_into(
                &scratch.attended,
                &block.proj_weight,
                &block.proj_bias,
                width,
                width,
                &mut scratch.projected,
                &mut scratch.kernel,
            );
            for (slot, &value) in hidden.iter_mut().zip(&scratch.projected) {
                *slot += value;
            }

            self.normalize(
                hidden,
                &block.ln2_weight,
                &block.ln2_bias,
                &mut scratch.normalized,
            );
            scratch.feed.clear();
            scratch.feed.resize(length * d_ff, 0.0);
            linear_into(
                &scratch.normalized,
                &block.fc_weight,
                &block.fc_bias,
                width,
                d_ff,
                &mut scratch.feed,
                &mut scratch.kernel,
            );
            for value in &mut scratch.feed {
                *value = gelu_tanh(*value);
            }
            scratch.projected.clear();
            scratch.projected.resize(length * width, 0.0);
            linear_into(
                &scratch.feed,
                &block.out_weight,
                &block.out_bias,
                d_ff,
                width,
                &mut scratch.projected,
                &mut scratch.kernel,
            );
            for (slot, &value) in hidden.iter_mut().zip(&scratch.projected) {
                *slot += value;
            }
        }
    }

    /// 逐行层归一化,目标缓冲按输入长度重新分配。
    ///
    /// `layer_norm_into` 按 `out.chunks_exact_mut(width)` 配对,缓冲短了会静默
    /// 写出零行,所以长度必须由这里保证。
    fn normalize(&self, x: &[f32], weight: &[f32], bias: &[f32], out: &mut Vec<f32>) {
        out.clear();
        out.resize(x.len(), 0.0);
        layer_norm_into(x, weight, bias, self.config.n_embd, out);
    }

    /// 多头自注意力:每个查询看**全部**位置,缩放 `1 / sqrt(head_dim)`,标准 softmax。
    fn attention(&self, qkv: &[f32], rows: usize, out: &mut [f32], scores: &mut Vec<f32>) {
        let width = self.config.n_embd;
        let n_head = self.config.n_head;
        let head_dim = self.config.head_dim();
        let scale = 1.0 / (head_dim as f32).sqrt();
        scores.clear();
        scores.resize(rows, 0.0);
        for row in 0..rows {
            for head in 0..n_head {
                let base = head * head_dim;
                let query_start = row * 3 * width + base;
                let query = &qkv[query_start..query_start + head_dim];
                let mut highest = f32::NEG_INFINITY;
                for (key, slot) in scores.iter_mut().enumerate().take(rows) {
                    let key_start = key * 3 * width + width + base;
                    let logit = dot(query, &qkv[key_start..key_start + head_dim]) * scale;
                    *slot = logit;
                    highest = highest.max(logit);
                }
                let mut total = 0.0f32;
                for score in scores[..rows].iter_mut() {
                    *score = (*score - highest).exp();
                    total += *score;
                }
                let target = &mut out[row * width + base..row * width + base + head_dim];
                target.fill(0.0);
                for (key, &score) in scores.iter().enumerate().take(rows) {
                    let weight = score / total;
                    let value_start = key * 3 * width + 2 * width + base;
                    let value = &qkv[value_start..value_start + head_dim];
                    for (slot, &value) in target.iter_mut().zip(value) {
                        *slot += weight * value;
                    }
                }
            }
        }
    }

    /// 一条候选的双向判别证据。不可评分时返回 `unscored`。
    ///
    /// `e_mean` 的逐维累加、`s_cloze` 的逐字点积、`feat` 的拼接顺序都在这里
    /// 固定,因此同一输入永远得到同一组比特。
    fn score_candidate(
        &self,
        key: &KeyEncoding,
        candidate: &str,
        scratch: &mut CandidateScratch,
    ) -> ModelEvidence {
        let width = self.config.n_embd;
        // 借出字符缓冲:长度/容量随 scratch 复用,逐候选不再分配。函数返回前
        // 无论走哪条路径都放回,保证下一次调用仍然零分配。
        let mut chars = std::mem::take(&mut scratch.chars);
        chars.clear();
        let mut known = 0usize;
        for ch in candidate.chars().take(self.config.max_cand_len) {
            chars.push(match self.index.get(&ch) {
                Some(&id) => {
                    known += 1;
                    id
                }
                None => UNK,
            });
        }
        if chars.is_empty() || known == 0 {
            scratch.chars = chars;
            return ModelEvidence::unscored(0.0);
        }
        let known_ratio = known as f32 / chars.len() as f32;

        scratch.mean.clear();
        scratch.mean.resize(width, 0.0);
        scratch.first.clear();
        scratch.first.resize(width, 0.0);
        scratch.last.clear();
        scratch.last.resize(width, 0.0);
        scratch.row.clear();
        scratch.row.resize(width, 0.0);
        let mut cloze_sum = 0.0f32;
        let last = chars.len() - 1;
        for (position, &id) in chars.iter().enumerate() {
            self.token_row_into((id as usize).min(self.config.vocab - 1), &mut scratch.row);
            if position == 0 {
                scratch.first.copy_from_slice(&scratch.row);
            }
            if position == last {
                scratch.last.copy_from_slice(&scratch.row);
            }
            let position_row = &self.cand_pos[position * width..(position + 1) * width];
            for ((mean, &token), &offset) in
                scratch.mean.iter_mut().zip(&scratch.row).zip(position_row)
            {
                *mean += token + offset;
            }
            cloze_sum += dot(&key.cloze, &scratch.row);
        }
        let count = chars.len() as f32;
        for mean in &mut scratch.mean {
            *mean /= count;
        }

        let inv_sqrt = 1.0 / (width as f32).sqrt();
        let s_cloze = (cloze_sum / count) * inv_sqrt;
        let s_left = dot(&key.left, &scratch.first) * inv_sqrt;
        let s_right = dot(&key.right, &scratch.last) * inv_sqrt;

        // v2:候选内相邻字二元项。同一请求内每个唯一 token id 的投影只做一次,
        // 候选只查表;`L <= 1` 时 s_bi 与 e_bi 都严格为 0。
        //
        // 末字只可能作为后继,永远不会作为前驱进入 `cand_bi_proj` 查表;单字
        // 候选更没有任何相邻对。因此只投影 `chars[..len - 1]` 里的唯一 token,
        // 跳过无用矩阵乘。`e_bi` 仍显式清零,`5 * width` 的输入布局不变。
        let (s_bi, feature_width) = if self.uses_candidate_pairs() {
            let mut s_bi = 0.0f32;
            scratch.bi.clear();
            scratch.bi.resize(width, 0.0);
            if chars.len() >= 2 {
                let weight = self
                    .cand_bi_proj_weight
                    .as_ref()
                    .expect("v2/v3 geometry check guarantees cand_bi_proj.weight");
                let bias = self
                    .cand_bi_proj_bias
                    .as_ref()
                    .expect("v2/v3 geometry check guarantees cand_bi_proj.bias");
                scratch.bi_row.clear();
                scratch.bi_row.resize(width, 0.0);
                for &id in &chars[..chars.len() - 1] {
                    if !scratch.bi_cache.contains_key(&id) {
                        self.token_row_into(
                            (id as usize).min(self.config.vocab - 1),
                            &mut scratch.bi_row,
                        );
                        scratch.bi.clear();
                        scratch.bi.resize(width, 0.0);
                        linear_into(
                            &scratch.bi_row,
                            weight,
                            bias,
                            width,
                            width,
                            &mut scratch.bi,
                            &mut scratch.kernel,
                        );
                        scratch.bi_cache.insert(id, scratch.bi.clone());
                    }
                }
                scratch.bi.clear();
                scratch.bi.resize(width, 0.0);
                let pairs = (chars.len() - 1) as f32;
                let mut bi_dot_sum = 0.0f32;
                for j in 0..chars.len() - 1 {
                    let projected = &scratch.bi_cache[&chars[j]];
                    let next = chars[j + 1];
                    self.token_row_into(
                        (next as usize).min(self.config.vocab - 1),
                        &mut scratch.bi_row,
                    );
                    bi_dot_sum += dot(projected, &scratch.bi_row);
                    for (slot, (&projected, &next)) in scratch
                        .bi
                        .iter_mut()
                        .zip(projected.iter().zip(&scratch.bi_row))
                    {
                        *slot += projected * next;
                    }
                }
                for value in &mut scratch.bi {
                    *value /= pairs;
                }
                s_bi = (bi_dot_sum / pairs) * inv_sqrt;
            }
            (s_bi, self.feature_width())
        } else {
            (0.0, self.feature_width())
        };

        // v3:逐字对全上下文的 cross-attention。`cross_dot` 同时进入 MLP 特征
        // 与标量残差;`cross_mul` / `cross_ctx` 留在 scratch 里直接拼进 feat。
        let cross_dot = if let Some(bank) = &key.cross {
            let encoder = self
                .cross
                .as_ref()
                .expect("v3 geometry check guarantees the cross encoder");
            self.cross_candidate_features(encoder, &chars, bank, scratch)
        } else {
            0.0
        };

        // feat = [e_mean, h_cloze * e_mean, h_l * e_first, h_r * e_last, e_bi,
        //         cross_mul, cross_ctx, cross_dot]
        // v1 是 4 * n_embd,v2 是 5 * n_embd,v3 再加 2 * d_cross + 1。
        scratch.feature.clear();
        scratch.feature.resize(feature_width, 0.0);
        scratch.feature[..width].copy_from_slice(&scratch.mean);
        let (masked, left, right) = if self.uses_cross_encoder() {
            (&key.cloze, &key.left, &key.right)
        } else {
            (&key.mask, &key.left_edge, &key.right_edge)
        };
        for ((slot, &masked), &mean) in scratch.feature[width..2 * width]
            .iter_mut()
            .zip(masked)
            .zip(&scratch.mean)
        {
            *slot = masked * mean;
        }
        for ((slot, &left), &first) in scratch.feature[2 * width..3 * width]
            .iter_mut()
            .zip(left)
            .zip(&scratch.first)
        {
            *slot = left * first;
        }
        for ((slot, &right), &last) in scratch.feature[3 * width..4 * width]
            .iter_mut()
            .zip(right)
            .zip(&scratch.last)
        {
            *slot = right * last;
        }
        if self.uses_candidate_pairs() {
            scratch.feature[4 * width..5 * width].copy_from_slice(&scratch.bi);
        }
        if self.uses_cross_encoder() {
            let d_cross = self.config.d_cross;
            let start = 5 * width;
            scratch.feature[start..start + d_cross].copy_from_slice(&scratch.cross_mul);
            scratch.feature[start + d_cross..start + 2 * d_cross]
                .copy_from_slice(&scratch.cross_ctx_sum);
            scratch.feature[start + 2 * d_cross] = cross_dot;
        }

        scratch.projected.clear();
        scratch.projected.resize(width, 0.0);
        linear_into(
            &scratch.feature,
            &self.cand_fc1_weight,
            &self.cand_fc1_bias,
            feature_width,
            width,
            &mut scratch.projected,
            &mut scratch.kernel,
        );
        for value in &mut scratch.projected {
            *value = gelu_tanh(*value);
        }
        let mlp = dot(&self.cand_fc2_weight, &scratch.projected) + self.cand_fc2_bias[0];

        let residual = if self.uses_cross_encoder() {
            mlp + s_cloze + s_left + s_right + s_bi + cross_dot
        } else {
            // v1/v2 保持原来的加法顺序,连 `+ 0.0` 都不额外引入。
            mlp + s_cloze + s_left + s_right + s_bi
        };
        let logit = f64::from(residual);
        scratch.chars = chars;
        ModelEvidence {
            bidirectional_logit: Some(logit),
            intent_logits: Some(key.intent_logits),
            confidence: Some(sigmoid(logit)),
            // 向后兼容:旧的 `known_ratio` 仍填双向覆盖率;新增独立字段让
            // 合并证据时可以区分 AR 与双向模型的覆盖率来源。
            known_ratio,
            bidirectional_known_ratio: Some(known_ratio),
            ..ModelEvidence::default()
        }
    }

    /// v3 的逐候选交叉特征。
    ///
    /// 输入 `chars` 是候选的 token id(未截断的窗口已在调用方完成),`bank` 是
    /// 本键共享的 `K_ctx` / `V_ctx`。返回 `cross_dot`;`cross_mul` 与
    /// `cross_ctx` 留在 `scratch` 里供特征拼接使用。
    fn cross_candidate_features(
        &self,
        encoder: &CrossEncoder,
        chars: &[u32],
        bank: &ContextBank,
        scratch: &mut CandidateScratch,
    ) -> f32 {
        let width = self.config.n_embd;
        let d_cross = self.config.d_cross;
        let rows = chars.len();

        // 1. 唯一字符投影缓存:同一 token id 在一个请求里只做一次矩阵乘。
        scratch.q_row.clear();
        scratch.q_row.resize(width, 0.0);
        scratch.q_char.clear();
        scratch.q_char.resize(d_cross, 0.0);
        for &id in chars {
            if !scratch.q_cache.contains_key(&id) {
                self.token_row_into((id as usize).min(self.config.vocab - 1), &mut scratch.q_row);
                scratch.q_char.clear();
                scratch.q_char.resize(d_cross, 0.0);
                linear_into(
                    &scratch.q_row,
                    &encoder.cand_q_proj_weight,
                    &encoder.cand_q_proj_bias,
                    width,
                    d_cross,
                    &mut scratch.q_char,
                    &mut scratch.kernel,
                );
                scratch.q_cache.insert(id, scratch.q_char.clone());
            }
        }

        // 2. x[j] = q_char[t_j] + cand_cross_pos[j];两端补零后一次算 3-tap。
        scratch.cross_x.clear();
        scratch.cross_x.resize((rows + 2) * d_cross, 0.0);
        for (position, &id) in chars.iter().enumerate() {
            let projected = &scratch.q_cache[&id];
            let offset = &encoder.cand_pos[position * d_cross..(position + 1) * d_cross];
            let target = &mut scratch.cross_x[(position + 1) * d_cross..(position + 2) * d_cross];
            for ((slot, &projected), &offset) in target.iter_mut().zip(projected).zip(offset) {
                *slot = projected + offset;
            }
        }

        scratch.zero_bias.clear();
        scratch.zero_bias.resize(d_cross, 0.0);
        scratch.cross_acc.clear();
        scratch.cross_acc.resize(rows * d_cross, 0.0);
        for (weight, offset) in [
            (&encoder.conv_prev_weight, 0usize),
            (&encoder.conv_self_weight, d_cross),
            (&encoder.conv_next_weight, 2 * d_cross),
        ] {
            scratch.cross_linear.clear();
            scratch.cross_linear.resize(rows * d_cross, 0.0);
            linear_into(
                &scratch.cross_x[offset..offset + rows * d_cross],
                weight,
                &scratch.zero_bias,
                d_cross,
                d_cross,
                &mut scratch.cross_linear,
                &mut scratch.kernel,
            );
            for (acc, &value) in scratch.cross_acc.iter_mut().zip(&scratch.cross_linear) {
                *acc += value;
            }
        }

        // 3. local = x + gelu_tanh(conv + bias),随后逐行 LayerNorm。
        scratch.cross_local.clear();
        scratch.cross_local.resize(rows * d_cross, 0.0);
        for (position, conv) in scratch.cross_acc.chunks_exact(d_cross).enumerate() {
            let source = &scratch.cross_x[(position + 1) * d_cross..(position + 2) * d_cross];
            let target = &mut scratch.cross_local[position * d_cross..(position + 1) * d_cross];
            for (index, ((slot, &source), &conv)) in
                target.iter_mut().zip(source).zip(conv).enumerate()
            {
                *slot = source + gelu_tanh(conv + encoder.conv_bias[index]);
            }
        }
        scratch.cross_h.clear();
        scratch.cross_h.resize(rows * d_cross, 0.0);
        layer_norm_into(
            &scratch.cross_local,
            &encoder.cross_ln_weight,
            &encoder.cross_ln_bias,
            d_cross,
            &mut scratch.cross_h,
        );

        // 4. 逐字对全部上下文做 cross-attention,FP32 稳定 softmax。
        let scale = 1.0 / (d_cross as f32).sqrt();
        scratch.cross_ctx.clear();
        scratch.cross_ctx.resize(d_cross, 0.0);
        scratch.cross_mul.clear();
        scratch.cross_mul.resize(d_cross, 0.0);
        scratch.cross_ctx_sum.clear();
        scratch.cross_ctx_sum.resize(d_cross, 0.0);
        let mut dot_sum = 0.0f32;
        for position in 0..rows {
            let h = &scratch.cross_h[position * d_cross..(position + 1) * d_cross];
            scratch.cross_scores.clear();
            scratch.cross_scores.resize(bank.len, 0.0);
            let mut highest = f32::NEG_INFINITY;
            for (context, score) in scratch.cross_scores.iter_mut().enumerate() {
                let key = &bank.k[context * d_cross..(context + 1) * d_cross];
                let logit = dot(h, key) * scale;
                *score = logit;
                highest = highest.max(logit);
            }
            let mut total = 0.0f32;
            for score in &mut scratch.cross_scores {
                *score = (*score - highest).exp();
                total += *score;
            }
            scratch.cross_ctx.fill(0.0);
            for (context, &score) in scratch.cross_scores.iter().enumerate() {
                let weight = score / total;
                let value = &bank.v[context * d_cross..(context + 1) * d_cross];
                for (ctx, &value) in scratch.cross_ctx.iter_mut().zip(value) {
                    *ctx += weight * value;
                }
            }
            for ((sum, &h), &ctx) in scratch.cross_mul.iter_mut().zip(h).zip(&scratch.cross_ctx) {
                *sum += h * ctx;
            }
            for (sum, &ctx) in scratch.cross_ctx_sum.iter_mut().zip(&scratch.cross_ctx) {
                *sum += ctx;
            }
            dot_sum += dot(h, &scratch.cross_ctx);
        }
        let count = rows as f32;
        for value in &mut scratch.cross_mul {
            *value /= count;
        }
        for value in &mut scratch.cross_ctx_sum {
            *value /= count;
        }
        (dot_sum / count) * scale
    }

    /// 把 `token.weight` 的一行完整展开成 `f32`(量化行先乘行缩放)。
    fn token_row_into(&self, row: usize, out: &mut [f32]) {
        let width = self.config.n_embd;
        let span = row * width..(row + 1) * width;
        match &self.token.inner {
            Tensor::Float(values) => out.copy_from_slice(&values[span]),
            Tensor::Quantized { values, scales } => {
                let scale = scales[row];
                for (slot, &value) in out.iter_mut().zip(&values[span]) {
                    *slot = f32::from(value) * scale;
                }
            }
            Tensor::Quantized4 {
                values,
                scales,
                zeros,
                group_size,
            } => dequant4_row_slice(
                values,
                scales,
                zeros.as_deref(),
                row,
                width,
                *group_size,
                out,
            ),
        }
    }
}

/// 拒绝任何非有限权重,避免 NaN 在注意力里扩散成整批不可用证据。
fn finite(name: &str, values: Vec<f32>) -> Result<Vec<f32>, ModelError> {
    if let Some(index) = values.iter().position(|value| !value.is_finite()) {
        return Err(ModelError::Geometry(format!(
            "{name}[{index}] is not a finite number"
        )));
    }
    Ok(values)
}

/// 数值稳定的 sigmoid,输入不是有限值时返回 0.5。
fn sigmoid(logit: f64) -> f32 {
    if logit.is_nan() {
        return 0.5;
    }
    let value = if logit >= 0.0 {
        1.0 / (1.0 + (-logit).exp())
    } else {
        let exponential = logit.exp();
        exponential / (1.0 + exponential)
    };
    (value as f32).clamp(0.0, 1.0)
}

/// 一个会话独占的双向 Transformer 评分服务。
///
/// 模型权重只读,多个会话可以共享同一份 [`BidirectionalTransformer`];前向
/// 工作区随服务走,不跨会话共享。
pub struct BidirectionalTransformerScorer {
    model: Arc<BidirectionalTransformer>,
    model_revision: u64,
}

impl BidirectionalTransformerScorer {
    /// `model_revision` 必须非 0;为 0 时只返回未评分证据并标记
    /// [`CompletionStatus::Unavailable`],不伪装任何分数。
    pub fn new(model: Arc<BidirectionalTransformer>, model_revision: u64) -> Self {
        Self {
            model,
            model_revision,
        }
    }

    /// 本服务声明的模型能力:右文、双向与意图都支持。
    pub const fn capabilities() -> ModelCapabilities {
        ModelCapabilities {
            supports_right_context: true,
            supports_bidirectional: true,
            supports_intent: true,
        }
    }

    /// 当前模型版本。
    pub fn model_revision(&self) -> u64 {
        self.model_revision
    }

    /// 当前模型。
    pub fn model(&self) -> &BidirectionalTransformer {
        &self.model
    }

    /// 评分一个请求。返回顺序与请求的候选顺序一致,超出预算的尾项不返回。
    ///
    /// 上下文取值规则:
    ///
    /// * 私密输入([`ScoreRequest::context`] 的 `private`)两侧都视作
    ///   `Unknown`,占位符是 `[UNKNOWN_LEFT]` / `[UNKNOWN_RIGHT]`;
    /// * 未取得的一侧也是 `Unknown`;确认为空的一侧用 `[EMPTY_LEFT]` /
    ///   `[EMPTY_RIGHT]`,两者不可混用;
    /// * `ScoreBudget::allow_right_context` 为假时右文同样按 `Unknown` 处理,
    ///   与 AR 评分器的能力/预算契约一致;
    /// * 击键串取 `ScoreRequest::input_raw` 的开头窗口。
    pub fn score_request(&mut self, request: &ScoreRequest) -> ScoreBatch {
        let selected = self.select_within_budget(request);
        let truncated = selected.len() < request.candidates.len();

        if self.model_revision == 0 {
            let scores = selected
                .iter()
                .map(|candidate| {
                    (
                        candidate.id,
                        ModelEvidence::unscored(self.model.known_ratio(&candidate.text)),
                    )
                })
                .collect();
            return ScoreBatch {
                frame_identity: request.frame_identity,
                model_revision: 0,
                scores,
                completion_status: CompletionStatus::Unavailable,
            };
        }

        let private = request.context.private;
        let left = if private {
            None
        } else {
            request.context.left.text()
        };
        let right = if private || !request.budget.allow_right_context {
            None
        } else {
            request.context.right.text()
        };
        let mut context_scratch = ForwardScratch::default();
        let key = self.model.encode_key(
            left,
            right,
            request.input_raw.as_str(),
            request.edit_intent,
            &mut context_scratch,
        );
        let mut candidate_scratch = CandidateScratch::default();

        let mut scores = Vec::with_capacity(selected.len());
        for candidate in selected {
            scores.push((
                candidate.id,
                self.model
                    .score_candidate(&key, &candidate.text, &mut candidate_scratch),
            ));
        }

        ScoreBatch {
            frame_identity: request.frame_identity,
            model_revision: self.model_revision,
            scores,
            completion_status: if truncated {
                CompletionStatus::PartialBudget
            } else {
                CompletionStatus::Complete
            },
        }
    }

    /// 按顺序装入候选,超出候选数或 Trie 节点预算即截断。
    fn select_within_budget<'a>(&self, request: &'a ScoreRequest) -> Vec<&'a ScoreCandidate> {
        let mut selected: Vec<&ScoreCandidate> = Vec::new();
        let mut prefixes: HashSet<&str> = HashSet::new();
        for candidate in &request.candidates {
            if selected.len() >= request.budget.max_candidates {
                break;
            }
            // 模型读不了的候选不展开任何前缀;它仍要占一个候选位并返回缺失证据。
            if self.model.scorable(&candidate.text) {
                let cost = trie_cost(&candidate.text, &prefixes);
                if prefixes.len() + cost > request.budget.max_trie_nodes {
                    break;
                }
                trie_add(&candidate.text, &mut prefixes);
            }
            selected.push(candidate);
        }
        selected
    }
}

impl std::fmt::Debug for BidirectionalTransformerScorer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BidirectionalTransformerScorer")
            .field("model_revision", &self.model_revision)
            .field("vocabulary", &self.model.vocabulary_len())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use lueying_ranking::{
        Candidate, CandidateId, CandidatePool, ContextMode, ContextSide, FrameIdentity,
        PoolRevision, ScoreBudget, SurroundingContext,
    };

    use crate::lm::weights::Pack;

    /// 合成词表:两个保留词 + 12 个单字符条目。下标即模型 token id。
    const VOCABULARY: [&str; 14] = [
        "<pad>", "<unk>", "你", "好", "我", "天", "气", "吗", "们", "开", "会", "x", "y", "z",
    ];

    const N_EMBD: usize = 16;
    const N_HEAD: usize = 2;
    const D_FF: usize = 16;
    const MAX_CONTEXT: usize = 32;
    const MAX_CANDIDATE: usize = 8;
    const MAX_CONTEXT_V3: usize = 128;
    const D_CROSS: usize = 16;
    const LEFT_WINDOW_V3: usize = 64;
    const RIGHT_WINDOW_V3: usize = 24;
    const INPUT_WINDOW_V3: usize = 32;

    /// 一个待写入的张量。`rows * cols` 个值,`quantized` 决定存成 F32 还是 I8。
    struct Spec {
        name: String,
        rows: usize,
        cols: usize,
        values: Vec<f32>,
        quantized: bool,
    }

    /// 夹具权重幅度。取 2 的幂,`i8 * 2^-3` 与 F32 的 `q * 2^-3` 逐位相等,
    /// 两种精度才能通过同一套浮点路径得到同一组比特。幅度小到注意力不会饱和,
    /// `[CLS]` 才真的看得见右文。
    const SCALE: f32 = 1.0 / 8.0;

    fn weight(count: usize, salt: usize) -> Vec<f32> {
        (0..count)
            .map(|index| ((((index * 13 + salt * 7) % 17) as f32) - 8.0) * SCALE)
            .collect()
    }

    fn spec(
        name: impl Into<String>,
        rows: usize,
        cols: usize,
        salt: usize,
        quantized: bool,
    ) -> Spec {
        Spec {
            name: name.into(),
            rows,
            cols,
            values: weight(rows * cols, salt),
            quantized,
        }
    }

    /// 一份几何完全合法的夹具。`quantized` 把矩阵张量写成 I8 + scale 1.0,
    /// 权重都是小整数,因此两种精度必须逐位同分。
    fn specs_with(version: Version, quantized: bool) -> Vec<Spec> {
        let width = N_EMBD;
        let vocab = VOCABULARY.len();
        let feature_width = match version {
            Version::V1 => 4 * width,
            Version::V2 => 5 * width,
            Version::V3 => 5 * width + 2 * D_CROSS + 1,
        };
        let context_len = if version == Version::V3 {
            MAX_CONTEXT_V3
        } else {
            MAX_CONTEXT
        };
        let mut specs = vec![
            spec("token.weight", vocab, width, 1, quantized),
            spec("special.weight", SPECIAL_ROWS, width, 2, false),
            spec("segment.weight", SEGMENT_ROWS, width, 3, false),
            spec("intent.weight", INTENT_CLASSES, width, 4, false),
            spec("pos.weight", context_len, width, 5, false),
            spec("cand_pos.weight", MAX_CANDIDATE, width, 6, false),
            spec("final_ln.weight", width, 1, 7, false),
            spec("final_ln.bias", width, 1, 8, false),
            spec("intent_head.weight", INTENT_CLASSES, width, 9, quantized),
            spec("intent_head.bias", INTENT_CLASSES, 1, 10, false),
            spec("cloze_proj.weight", width, width, 11, quantized),
            spec("cloze_proj.bias", width, 1, 12, false),
            spec("left_proj.weight", width, width, 13, quantized),
            spec("left_proj.bias", width, 1, 14, false),
            spec("right_proj.weight", width, width, 15, quantized),
            spec("right_proj.bias", width, 1, 16, false),
            spec("cand_fc1.weight", width, feature_width, 17, quantized),
            spec("cand_fc1.bias", width, 1, 18, false),
            spec("cand_fc2.weight", 1, width, 19, false),
            spec("cand_fc2.bias", 1, 1, 20, false),
        ];
        if version != Version::V1 {
            specs.push(spec("cand_bi_proj.weight", width, width, 21, quantized));
            specs.push(spec("cand_bi_proj.bias", width, 1, 22, false));
        }
        if version == Version::V3 {
            specs.extend([
                spec("ctx_k_proj.weight", D_CROSS, width, 23, quantized),
                spec("ctx_k_proj.bias", D_CROSS, 1, 24, false),
                spec("ctx_v_proj.weight", D_CROSS, width, 25, quantized),
                spec("ctx_v_proj.bias", D_CROSS, 1, 26, false),
                spec("cand_q_proj.weight", D_CROSS, width, 27, quantized),
                spec("cand_q_proj.bias", D_CROSS, 1, 28, false),
                spec("cand_conv_prev.weight", D_CROSS, D_CROSS, 29, quantized),
                spec("cand_conv_self.weight", D_CROSS, D_CROSS, 30, quantized),
                spec("cand_conv_next.weight", D_CROSS, D_CROSS, 31, quantized),
                spec("cand_conv.bias", D_CROSS, 1, 47, false),
                spec("cand_cross_ln.weight", D_CROSS, 1, 48, false),
                spec("cand_cross_ln.bias", D_CROSS, 1, 49, false),
                spec("cand_cross_pos.weight", MAX_CANDIDATE, D_CROSS, 50, false),
            ]);
        }
        for layer in 0..1 {
            let salt = 32 + layer * 16;
            let name = |suffix: &str| format!("blocks.{layer}.{suffix}");
            specs.extend([
                spec(name("ln1.weight"), width, 1, salt, false),
                spec(name("ln1.bias"), width, 1, salt + 1, false),
                spec(name("qkv.weight"), 3 * width, width, salt + 2, quantized),
                spec(name("qkv.bias"), 3 * width, 1, salt + 3, false),
                spec(name("proj.weight"), width, width, salt + 4, quantized),
                spec(name("proj.bias"), width, 1, salt + 5, false),
                spec(name("ln2.weight"), width, 1, salt + 6, false),
                spec(name("ln2.bias"), width, 1, salt + 7, false),
                spec(name("fc.weight"), D_FF, width, salt + 8, quantized),
                spec(name("fc.bias"), D_FF, 1, salt + 9, false),
                spec(name("out.weight"), width, D_FF, salt + 10, quantized),
                spec(name("out.bias"), width, 1, salt + 11, false),
            ]);
        }
        specs
    }

    fn specs(quantized: bool) -> Vec<Spec> {
        specs_with(Version::V1, quantized)
    }

    fn specs_v2(quantized: bool) -> Vec<Spec> {
        specs_with(Version::V2, quantized)
    }

    fn specs_v3(quantized: bool) -> Vec<Spec> {
        specs_with(Version::V3, quantized)
    }

    fn config_for(version: Version) -> BidirectionalConfig {
        let (max_context_len, left_window, right_window, input_window, d_cross) =
            if version == Version::V3 {
                (
                    MAX_CONTEXT_V3,
                    LEFT_WINDOW_V3,
                    RIGHT_WINDOW_V3,
                    INPUT_WINDOW_V3,
                    D_CROSS,
                )
            } else {
                (
                    MAX_CONTEXT,
                    DEFAULT_LEFT_WINDOW,
                    DEFAULT_RIGHT_WINDOW,
                    DEFAULT_INPUT_WINDOW,
                    0,
                )
            };
        BidirectionalConfig {
            vocab: VOCABULARY.len(),
            n_layer: 1,
            n_head: N_HEAD,
            n_embd: N_EMBD,
            d_ff: D_FF,
            max_context_len,
            max_cand_len: MAX_CANDIDATE,
            left_window,
            right_window,
            input_window,
            d_cross,
        }
    }

    fn pack(specs: &[Spec], format: &str) -> Vec<u8> {
        let version = match format {
            FORMAT_V3 => Version::V3,
            FORMAT_V2 => Version::V2,
            _ => Version::V1,
        };
        pack_with(specs, format, config_for(version))
    }

    fn pack_with(specs: &[Spec], format: &str, config: BidirectionalConfig) -> Vec<u8> {
        pack_metadata(specs, format, &serde_json::to_string(&config).unwrap())
    }

    fn pack_metadata(specs: &[Spec], format: &str, config_json: &str) -> Vec<u8> {
        let mut bytes = Vec::new();
        let mut packer = Pack::default();
        for spec in specs {
            let shape = [spec.rows, spec.cols];
            if spec.quantized {
                let quantized = Tensor::Quantized {
                    values: spec
                        .values
                        .iter()
                        .map(|value| (value / SCALE).round() as i8)
                        .collect::<Vec<i8>>()
                        .into(),
                    scales: vec![SCALE; spec.rows],
                };
                packer.matrix(&spec.name, shape, &quantized);
            } else {
                packer.float(&spec.name, &shape, &spec.values);
            }
        }
        let metadata = std::collections::BTreeMap::from([
            ("format", format.to_owned()),
            ("config", config_json.to_owned()),
            ("vocab", serde_json::to_string(&VOCABULARY).unwrap()),
            ("attribution", "test fixture".to_owned()),
            ("license", "synthetic".to_owned()),
        ]);
        packer.write(&mut bytes, metadata).unwrap();
        bytes
    }

    fn model() -> BidirectionalTransformer {
        BidirectionalTransformer::load(&pack(&specs(false), FORMAT)).expect("fixture loads")
    }

    fn model_v2() -> BidirectionalTransformer {
        BidirectionalTransformer::load(&pack(&specs_v2(false), FORMAT_V2))
            .expect("v2 fixture loads")
    }

    fn model_v3() -> BidirectionalTransformer {
        BidirectionalTransformer::load(&pack(&specs_v3(false), FORMAT_V3))
            .expect("v3 fixture loads")
    }

    fn candidates(texts: &[&str]) -> Vec<ScoreCandidate> {
        texts
            .iter()
            .enumerate()
            .map(|(index, text)| ScoreCandidate::new(CandidateId(index as u32), *text))
            .collect()
    }

    fn request(context: SurroundingContext, texts: &[&str]) -> ScoreRequest {
        let mut request = ScoreRequest::new(
            FrameIdentity::new(PoolRevision(3), 9, 2, 5),
            context,
            candidates(texts),
        );
        request.capabilities = BidirectionalTransformerScorer::capabilities();
        request.budget = ScoreBudget {
            allow_right_context: true,
            ..ScoreBudget::default()
        };
        request
    }

    fn pool_for(texts: &[&str]) -> CandidatePool {
        CandidatePool::with_candidates(
            PoolRevision(3),
            texts
                .iter()
                .map(|text| Candidate::new(*text, lueying_ranking::Source::Dictionary)),
        )
    }

    fn logits(batch: &ScoreBatch) -> Vec<f64> {
        batch
            .scores
            .iter()
            .map(|(_, evidence)| evidence.bidirectional_logit.expect("scored"))
            .collect()
    }

    fn python_v3_parity_fixture() -> Option<std::path::PathBuf> {
        if let Ok(directory) = std::env::var("LUEYING_V3_PARITY_DIR") {
            return Some(std::path::PathBuf::from(directory));
        }
        let script = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../tools/ranking/train_phase8_bidirectional.py");
        if !script.is_file() {
            return None;
        }
        let probe = std::process::Command::new("python3")
            .arg("--version")
            .output()
            .ok()?;
        if !probe.status.success() {
            return None;
        }
        let directory =
            std::env::temp_dir().join(format!("lueying-v3-parity-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&directory);
        std::fs::create_dir_all(&directory).ok()?;
        let output = std::process::Command::new("python3")
            .arg("-B")
            .arg(&script)
            .arg("--export-v3-parity")
            .arg(&directory)
            .output()
            .ok()?;
        if !output.status.success() {
            eprintln!(
                "v3 parity export failed: {}",
                String::from_utf8_lossy(&output.stderr)
            );
            return None;
        }
        Some(directory)
    }

    /// 关键验收:Python 导出的微型 v3 F32 资产被 Rust 加载后,逐样本的
    /// `bidirectional_logit` 与 Python 纯参考前向的最大绝对误差必须 < 1e-4。
    #[test]
    fn python_v3_export_matches_the_rust_runtime_within_1e_4() {
        let Some(directory) = python_v3_parity_fixture() else {
            eprintln!("python3 or the v3 exporter is unavailable; parity check skipped");
            return;
        };
        let bytes =
            std::fs::read(directory.join("tiny-v3.safetensors")).expect("python v3 fixture exists");
        let model = Arc::new(BidirectionalTransformer::load(&bytes).expect("v3 fixture loads"));
        let i8_bytes = std::fs::read(directory.join("tiny-v3-i8.safetensors"))
            .expect("python v3 I8 fixture exists");
        let i8_model =
            Arc::new(BidirectionalTransformer::load(&i8_bytes).expect("v3 I8 fixture loads"));
        assert_eq!(model.config().d_cross, 16);
        assert_eq!(i8_model.config().d_cross, 16);
        let cases: serde_json::Value = serde_json::from_slice(
            &std::fs::read(directory.join("tiny-v3-cases.json")).expect("cases file exists"),
        )
        .expect("cases parse");
        let cases = cases["cases"].as_array().expect("cases array");
        assert!(!cases.is_empty());
        let mut scorers = [
            BidirectionalTransformerScorer::new(Arc::clone(&model), 1),
            BidirectionalTransformerScorer::new(i8_model, 1),
        ];
        let mut maximum = [0.0f64; 2];
        let mut scored = [0usize; 2];
        for case in cases {
            let context = SurroundingContext {
                left: match case["left"].as_str() {
                    Some(text) => ContextSide::Known(text.to_owned()),
                    None => ContextSide::Unknown,
                },
                right: match case["right"].as_str() {
                    Some(text) => ContextSide::Known(text.to_owned()),
                    None => ContextSide::Unknown,
                },
                ..SurroundingContext::default()
            };
            let intent = match case["intent"].as_u64().unwrap_or(0) {
                1 => EditIntent::Insert,
                2 => EditIntent::ReplaceSelection,
                3 => EditIntent::LocalCompletion,
                _ => EditIntent::Continuation,
            };
            let texts: Vec<&str> = case["candidates"]
                .as_array()
                .expect("candidate array")
                .iter()
                .map(|text| text.as_str().expect("candidate string"))
                .collect();
            let mut request = request(context, &texts);
            request.edit_intent = intent;
            request.input_raw = case["input_raw"].as_str().unwrap_or_default().to_owned();
            let expected = case["expected"].as_array().expect("expected array");
            for (index, scorer) in scorers.iter_mut().enumerate() {
                let batch = scorer.score_request(&request);
                assert_eq!(batch.scores.len(), expected.len());
                for ((_, evidence), expected) in batch.scores.iter().zip(expected) {
                    let actual = evidence
                        .bidirectional_logit
                        .expect("python case is scorable");
                    let expected = expected.as_f64().expect("expected number");
                    maximum[index] = maximum[index].max((actual - expected).abs());
                    scored[index] += 1;
                }
            }
        }
        println!(
            "python v3 parity: F32 {} logits max |delta| = {:.3e}; I8 {} logits max |delta| = {:.3e}",
            scored[0], maximum[0], scored[1], maximum[1]
        );
        assert!(scored[0] > 0 && scored[1] == scored[0]);
        assert!(
            maximum[0] < 1e-4,
            "python/rust v3 F32 logits differ by {:.3e}",
            maximum[0]
        );
        assert!(
            maximum[1] < 0.2,
            "python/rust v3 I8 logits differ by {:.3e}",
            maximum[1]
        );
    }

    /// 逐行参照公式:不调用 `score_candidate`,只用公开数学内核重新算一遍 v2 候选分。
    fn reference_v2_logit(
        model: &BidirectionalTransformer,
        key: &KeyEncoding,
        candidate: &str,
    ) -> f64 {
        let width = model.config.n_embd;
        let chars: Vec<u32> = candidate
            .chars()
            .take(model.config.max_cand_len)
            .map(|ch| model.index.get(&ch).copied().unwrap_or(UNK))
            .collect();
        let mut row = vec![0.0f32; width];
        let mut mean = vec![0.0f32; width];
        let mut first = vec![0.0f32; width];
        let mut last = vec![0.0f32; width];
        let mut cloze_sum = 0.0f32;
        for (position, &id) in chars.iter().enumerate() {
            model.token_row_into(id as usize, &mut row);
            if position == 0 {
                first.copy_from_slice(&row);
            }
            if position == chars.len() - 1 {
                last.copy_from_slice(&row);
            }
            let position_row = &model.cand_pos[position * width..(position + 1) * width];
            for index in 0..width {
                mean[index] += row[index] + position_row[index];
            }
            cloze_sum += dot(&key.cloze, &row);
        }
        let count = chars.len() as f32;
        for value in &mut mean {
            *value /= count;
        }
        let inv_sqrt = 1.0 / (width as f32).sqrt();
        let s_cloze = (cloze_sum / count) * inv_sqrt;
        let s_left = dot(&key.left, &first) * inv_sqrt;
        let s_right = dot(&key.right, &last) * inv_sqrt;

        let mut e_bi = vec![0.0f32; width];
        let mut s_bi = 0.0f32;
        if chars.len() >= 2 {
            let pairs = (chars.len() - 1) as f32;
            let weight = model.cand_bi_proj_weight.as_ref().expect("v2 weight");
            let bias = model.cand_bi_proj_bias.as_ref().expect("v2 bias");
            let mut kernel = LinearScratch::default();
            let mut dot_sum = 0.0f32;
            for j in 0..chars.len() - 1 {
                model.token_row_into(chars[j] as usize, &mut row);
                let mut projected = vec![0.0f32; width];
                linear_into(
                    &row,
                    weight,
                    bias,
                    width,
                    width,
                    &mut projected,
                    &mut kernel,
                );
                model.token_row_into(chars[j + 1] as usize, &mut row);
                dot_sum += dot(&projected, &row);
                for index in 0..width {
                    e_bi[index] += projected[index] * row[index];
                }
            }
            s_bi = (dot_sum / pairs) * inv_sqrt;
            for value in &mut e_bi {
                *value /= pairs;
            }
        }

        let mut feature = vec![0.0f32; 5 * width];
        feature[..width].copy_from_slice(&mean);
        for index in 0..width {
            feature[width + index] = key.mask[index] * mean[index];
            feature[2 * width + index] = key.left_edge[index] * first[index];
            feature[3 * width + index] = key.right_edge[index] * last[index];
            feature[4 * width + index] = e_bi[index];
        }
        let mut hidden = vec![0.0f32; width];
        let mut kernel = LinearScratch::default();
        linear_into(
            &feature,
            &model.cand_fc1_weight,
            &model.cand_fc1_bias,
            5 * width,
            width,
            &mut hidden,
            &mut kernel,
        );
        for value in &mut hidden {
            *value = gelu_tanh(*value);
        }
        let mlp = dot(&model.cand_fc2_weight, &hidden) + model.cand_fc2_bias[0];
        f64::from(mlp + s_cloze + s_left + s_right + s_bi)
    }

    #[test]
    fn the_f32_and_i8_fixtures_load_with_the_declared_geometry() {
        let model = model();
        assert_eq!(model.config().vocab, VOCABULARY.len());
        assert_eq!(model.config().n_embd, N_EMBD);
        assert_eq!(model.context_length(), MAX_CONTEXT);
        assert_eq!(model.max_candidate_len(), MAX_CANDIDATE);
        assert!(model.knows('你'));
        assert!(!model.knows('q'));
        assert_eq!(model.known_ratio("你好q"), 2.0 / 3.0);
        assert_eq!(model.known_ratio(""), 0.0);
        assert_eq!(model.attribution(), "test fixture");
    }

    #[test]
    fn the_i8_fixture_scores_bit_for_bit_like_the_f32_one() {
        let f32_model = model();
        let i8_model = BidirectionalTransformer::load(&pack(&specs(true), FORMAT))
            .expect("quantized fixture loads");
        let request = request(
            SurroundingContext::with_right("我", "吗你"),
            &["你好", "你吗", "好吗"],
        );
        let mut f32_scorer = BidirectionalTransformerScorer::new(Arc::new(f32_model), 1);
        let mut i8_scorer = BidirectionalTransformerScorer::new(Arc::new(i8_model), 1);
        let f32_batch = f32_scorer.score_request(&request);
        let i8_batch = i8_scorer.score_request(&request);
        let bits = |batch: &ScoreBatch| -> Vec<u64> {
            logits(batch).into_iter().map(f64::to_bits).collect()
        };
        assert_eq!(bits(&f32_batch), bits(&i8_batch));
        for (_, evidence) in &i8_batch.scores {
            assert!(evidence.confidence.is_some());
        }
    }

    #[test]
    fn the_v2_fixture_loads_with_its_extra_pair_projection() {
        let model = model_v2();
        assert_eq!(model.config().vocab, VOCABULARY.len());
        assert_eq!(model.config().n_embd, N_EMBD);
        assert!(model.uses_candidate_pairs());
        assert!(model.cand_bi_proj_weight.is_some());
        assert!(model.cand_bi_proj_bias.is_some());
        // v2 的候选 MLP 输入是 5 * n_embd。
        assert_eq!(model.cand_fc1_weight.len(), N_EMBD * 5 * N_EMBD);
    }

    #[test]
    fn the_v2_i8_fixture_scores_bit_for_bit_like_the_f32_one() {
        let f32_model = model_v2();
        let i8_model = BidirectionalTransformer::load(&pack(&specs_v2(true), FORMAT_V2))
            .expect("quantized v2 fixture loads");
        let request = request(
            SurroundingContext::with_right("我", "吗你"),
            &["你好", "好你", "你吗"],
        );
        let mut f32_scorer = BidirectionalTransformerScorer::new(Arc::new(f32_model), 1);
        let mut i8_scorer = BidirectionalTransformerScorer::new(Arc::new(i8_model), 1);
        let f32_batch = f32_scorer.score_request(&request);
        let i8_batch = i8_scorer.score_request(&request);
        let bits = |batch: &ScoreBatch| -> Vec<u64> {
            logits(batch).into_iter().map(f64::to_bits).collect()
        };
        assert_eq!(bits(&f32_batch), bits(&i8_batch));
    }

    #[test]
    fn the_v2_forward_matches_the_line_by_line_reference_formula() {
        let model = model_v2();
        let mut scratch = ForwardScratch::default();
        let key = model.encode_key(
            Some("我"),
            Some("吗你"),
            "nihao",
            EditIntent::Insert,
            &mut scratch,
        );
        let mut candidate_scratch = CandidateScratch::default();
        for text in ["你好", "好你", "你吗", "我"] {
            let evidence = model.score_candidate(&key, text, &mut candidate_scratch);
            let logit = evidence.bidirectional_logit.expect("scored");
            let reference = reference_v2_logit(&model, &key, text);
            assert_eq!(
                logit.to_bits(),
                reference.to_bits(),
                "{text}: score_candidate 与逐行参照公式不一致"
            );
        }
    }

    #[test]
    fn the_v2_pair_projection_skips_single_chars_and_last_predecessors() {
        let model = model_v2();
        let mut forward = ForwardScratch::default();
        let key = model.encode_key(
            Some("我"),
            Some("吗你"),
            "nihao",
            EditIntent::Insert,
            &mut forward,
        );
        for text in ["我", "你好", "好吗", "你好吗", "我们开会"] {
            let mut scratch = CandidateScratch::default();
            let evidence = model.score_candidate(&key, text, &mut scratch);
            let expected = reference_v2_logit(&model, &key, text);
            assert_eq!(
                evidence
                    .bidirectional_logit
                    .expect("candidate is scored")
                    .to_bits(),
                expected.to_bits(),
                "{text}: skip optimization changed the logit"
            );

            // 末字永远不是前驱,单字没有相邻对;缓存只应包含 `chars[..len-1]`
            // 里的唯一 token。输出 logit 与旧的全字符缓存版本逐位一致。
            let chars: Vec<u32> = text
                .chars()
                .take(model.config.max_cand_len)
                .map(|ch| model.index.get(&ch).copied().unwrap_or(UNK))
                .collect();
            let expected_cache: std::collections::HashSet<u32> = chars
                [..chars.len().saturating_sub(1)]
                .iter()
                .copied()
                .collect();
            let actual_cache: std::collections::HashSet<u32> =
                scratch.bi_cache.keys().copied().collect();
            assert_eq!(actual_cache, expected_cache, "{text}: cache contents");

            // 复用已填充的缓存再算一次,必须完全命中并保持逐位相同。
            let cached = model.score_candidate(&key, text, &mut scratch);
            assert_eq!(
                cached.bidirectional_logit.map(f64::to_bits),
                evidence.bidirectional_logit.map(f64::to_bits),
                "{text}: cached projection changed the logit"
            );
        }
    }

    #[test]
    fn the_v2_pair_term_reacts_to_adjacent_swaps_and_collocations() {
        let model = Arc::new(model_v2());
        let mut scorer = BidirectionalTransformerScorer::new(model, 1);
        let batch = scorer.score_request(&request(
            SurroundingContext::with_right("我", "吗"),
            &["你好", "好你", "你吗", "我吗"],
        ));
        let scores = logits(&batch);
        // 同一组字只交换相邻顺序:逐字特征完全相同,只有相邻二元项能区分。
        assert_ne!(
            scores[0].to_bits(),
            scores[1].to_bits(),
            "相邻两字互换必须改变 v2 logit"
        );
        assert_ne!(scores[2].to_bits(), scores[3].to_bits());
        // 单字候选没有相邻对,e_bi 与 s_bi 严格为 0,但仍能正常评分。
        let single = scorer.score_request(&request(
            SurroundingContext::with_right("我", "吗"),
            &["我"],
        ));
        assert!(logits(&single)[0].is_finite());
    }

    #[test]
    fn legacy_configs_without_window_fields_keep_the_old_defaults() {
        // 现网 v2 文件的 config JSON 没有新键;反序列化必须落到 32 / 24 / 24 / 0。
        let legacy_json = r#"{"vocab":14,"n_layer":1,"n_head":2,"n_embd":16,"d_ff":16,"max_context_len":32,"max_cand_len":8}"#;
        let legacy = BidirectionalTransformer::load(&pack_metadata(
            &specs_v2(false),
            FORMAT_V2,
            legacy_json,
        ))
        .expect("legacy v2 config loads");
        assert_eq!(legacy.config().left_window, DEFAULT_LEFT_WINDOW);
        assert_eq!(legacy.config().right_window, DEFAULT_RIGHT_WINDOW);
        assert_eq!(legacy.config().input_window, DEFAULT_INPUT_WINDOW);
        assert_eq!(legacy.config().d_cross, 0);
        // 显式写出缺省值的配置必须得到逐位相同的分数。
        let implicit = model_v2();
        let request = request(
            SurroundingContext::with_right("我们", "吗你好"),
            &["你好", "好你", "你吗"],
        );
        let mut legacy_scorer = BidirectionalTransformerScorer::new(Arc::new(legacy), 1);
        let mut default_scorer = BidirectionalTransformerScorer::new(Arc::new(implicit), 1);
        let a = legacy_scorer.score_request(&request);
        let b = default_scorer.score_request(&request);
        assert_eq!(
            logits(&a).into_iter().map(f64::to_bits).collect::<Vec<_>>(),
            logits(&b).into_iter().map(f64::to_bits).collect::<Vec<_>>()
        );
    }

    #[test]
    fn the_deployed_v2_asset_still_loads_without_the_new_config_keys() {
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../data/rerank-bidirectional-v1.safetensors");
        let Ok(bytes) = std::fs::read(path) else {
            return;
        };
        let model = BidirectionalTransformer::load(&bytes).expect("deployed v2 asset loads");
        assert_eq!(model.version, Version::V2);
        assert_eq!(model.config().left_window, DEFAULT_LEFT_WINDOW);
        assert_eq!(model.config().right_window, DEFAULT_RIGHT_WINDOW);
        assert_eq!(model.config().input_window, DEFAULT_INPUT_WINDOW);
        assert_eq!(model.config().d_cross, 0);
        assert!(!model.uses_cross_encoder());
        let mut scorer = BidirectionalTransformerScorer::new(Arc::new(model), 1);
        let batch = scorer.score_request(&request(
            SurroundingContext::with_right("今天", "天气"),
            &["你好", "我们", "输入"],
        ));
        assert_eq!(batch.scores.len(), 3);
        for (_, evidence) in &batch.scores {
            assert!(evidence.bidirectional_logit.is_some_and(f64::is_finite));
        }
    }

    #[test]
    fn the_v3_fixture_loads_with_cross_geometry() {
        let model = model_v3();
        assert_eq!(model.config().d_cross, D_CROSS);
        assert_eq!(model.config().left_window, LEFT_WINDOW_V3);
        assert_eq!(model.config().right_window, RIGHT_WINDOW_V3);
        assert_eq!(model.config().input_window, INPUT_WINDOW_V3);
        assert!(model.uses_candidate_pairs());
        assert!(model.uses_cross_encoder());
        assert!(model.cross.is_some());
        assert_eq!(
            model.cand_fc1_weight.len(),
            N_EMBD * (5 * N_EMBD + 2 * D_CROSS + 1)
        );
        let cross = model.cross.as_ref().unwrap();
        assert_eq!(cross.cand_pos.len(), MAX_CANDIDATE * D_CROSS);
        assert_eq!(cross.ctx_k_proj_weight.len(), D_CROSS * N_EMBD);
        assert_eq!(cross.conv_self_weight.len(), D_CROSS * D_CROSS);
    }

    #[test]
    fn the_v3_i8_fixture_scores_bit_for_bit_like_the_f32_one() {
        let f32_model = model_v3();
        let i8_model = BidirectionalTransformer::load(&pack(&specs_v3(true), FORMAT_V3))
            .expect("quantized v3 fixture loads");
        let request = request(
            SurroundingContext::with_right("我们", "吗你好"),
            &["你好", "好你", "你", "我们开会"],
        );
        let mut f32_scorer = BidirectionalTransformerScorer::new(Arc::new(f32_model), 1);
        let mut i8_scorer = BidirectionalTransformerScorer::new(Arc::new(i8_model), 1);
        let f32_batch = f32_scorer.score_request(&request);
        let i8_batch = i8_scorer.score_request(&request);
        let bits = |batch: &ScoreBatch| -> Vec<u64> {
            logits(batch).into_iter().map(f64::to_bits).collect()
        };
        assert_eq!(bits(&f32_batch), bits(&i8_batch));
    }

    #[test]
    fn the_v3_forward_covers_single_multi_long_and_right_states() {
        let model = Arc::new(model_v3());
        let mut scorer = BidirectionalTransformerScorer::new(Arc::clone(&model), 1);
        let long_left = "我们".repeat(LEFT_WINDOW_V3 / 2);
        assert_eq!(long_left.chars().count(), LEFT_WINDOW_V3);
        let texts = ["我", "你好", "好你", "我们"];

        let mut unknown = SurroundingContext::with_right(long_left.as_str(), "");
        unknown.right = ContextSide::Unknown;
        let unknown_scores = logits(&scorer.score_request(&request(unknown, &texts)));

        let empty = SurroundingContext::with_right(long_left.as_str(), "");
        let empty_scores = logits(&scorer.score_request(&request(empty, &texts)));

        let text = SurroundingContext::with_right(long_left.as_str(), "天气");
        let text_scores = logits(&scorer.score_request(&request(text, &texts)));

        for scores in [&unknown_scores, &empty_scores, &text_scores] {
            assert_eq!(scores.len(), texts.len());
            assert!(scores.iter().all(|value| value.is_finite()));
        }
        // UNKNOWN_* 与 EMPTY_* 是不同的特殊行,右文正文也必须进入交互。
        for index in 0..texts.len() {
            assert_ne!(
                unknown_scores[index].to_bits(),
                empty_scores[index].to_bits()
            );
            assert_ne!(empty_scores[index].to_bits(), text_scores[index].to_bits());
        }
    }

    #[test]
    fn the_v3_candidate_cache_is_reused_bit_for_bit() {
        let model = model_v3();
        let mut forward = ForwardScratch::default();
        let key = model.encode_key(
            Some("我们"),
            Some("天气"),
            "nihao",
            EditIntent::Insert,
            &mut forward,
        );
        let mut scratch = CandidateScratch::default();
        let first = model.score_candidate(&key, "你好", &mut scratch);
        let expected_cache: std::collections::HashSet<u32> = ["你", "好"]
            .iter()
            .map(|ch| model.index[&ch.chars().next().unwrap()])
            .collect();
        assert_eq!(
            scratch
                .q_cache
                .keys()
                .copied()
                .collect::<std::collections::HashSet<_>>(),
            expected_cache
        );
        let cached = model.score_candidate(&key, "你好", &mut scratch);
        assert_eq!(
            first.bidirectional_logit.map(f64::to_bits),
            cached.bidirectional_logit.map(f64::to_bits)
        );
        // 同一请求的第二次完整打分也必须逐位一致。
        let model = Arc::new(model);
        let mut scorer = BidirectionalTransformerScorer::new(model, 1);
        let request = request(
            SurroundingContext::with_right("我们", "天气"),
            &["你好", "好你", "你"],
        );
        let a = scorer.score_request(&request);
        let b = scorer.score_request(&request);
        assert_eq!(
            logits(&a).into_iter().map(f64::to_bits).collect::<Vec<_>>(),
            logits(&b).into_iter().map(f64::to_bits).collect::<Vec<_>>()
        );
        // 相邻字符互换会改变 3-tap 与 cross 特征,因此 logit 必须不同。
        assert_ne!(logits(&a)[0].to_bits(), logits(&a)[1].to_bits());
    }

    #[test]
    fn v3_known_ratio_keeps_its_legacy_semantics() {
        let model = Arc::new(model_v3());
        let mut scorer = BidirectionalTransformerScorer::new(model, 1);
        let batch = scorer.score_request(&request(
            SurroundingContext::with_right("我", "吗"),
            &["你好q", "qq", "我"],
        ));
        assert_eq!(batch.scores[0].1.known_ratio, 2.0 / 3.0);
        assert_eq!(batch.scores[0].1.bidirectional_known_ratio, Some(2.0 / 3.0));
        assert!(batch.scores[0].1.bidirectional_logit.is_some());
        assert_eq!(batch.scores[1].1.known_ratio, 0.0);
        // 未评分证据沿用旧语义:只填 `known_ratio`,不伪造双向覆盖率。
        assert_eq!(batch.scores[1].1.bidirectional_known_ratio, None);
        assert_eq!(batch.scores[1].1.bidirectional_logit, None);
        assert_eq!(batch.scores[2].1.known_ratio, 1.0);
    }

    #[test]
    fn v3_geometry_is_versioned_and_strict() {
        // v3 布局不能冒充 v2/v1。
        let error = BidirectionalTransformer::load(&pack_with(
            &specs_v3(false),
            FORMAT_V2,
            config_for(Version::V3),
        ))
        .unwrap_err();
        assert!(matches!(error, ModelError::Header(_)), "{error:?}");
        // v2 布局也不能冒充 v3。
        let error = BidirectionalTransformer::load(&pack_with(
            &specs_v2(false),
            FORMAT_V3,
            config_for(Version::V2),
        ))
        .unwrap_err();
        assert!(matches!(error, ModelError::Header(_)), "{error:?}");
        // v3 缺张量必须拒绝。
        let mut missing = specs_v3(false);
        missing.retain(|spec| spec.name != "cand_conv.bias");
        let error = BidirectionalTransformer::load(&pack(&missing, FORMAT_V3)).unwrap_err();
        assert!(
            matches!(&error, ModelError::MissingTensor(name) if name == "cand_conv.bias"),
            "{error:?}"
        );
        // v3 的交叉位置表形状必须匹配。
        let mut wrong = specs_v3(false);
        for spec in &mut wrong {
            if spec.name == "cand_cross_pos.weight" {
                spec.cols = D_CROSS / 2;
                spec.values.truncate(spec.rows * spec.cols);
            }
        }
        let error = BidirectionalTransformer::load(&pack(&wrong, FORMAT_V3)).unwrap_err();
        assert!(
            matches!(&error, ModelError::Geometry(message) if message.contains("cand_cross_pos.weight")),
            "{error:?}"
        );
    }

    #[test]
    fn the_v1_layout_stays_loadable_and_geometry_is_versioned() {
        // v1 仍按原布局加载。
        let v1 = model();
        assert!(!v1.uses_candidate_pairs());
        assert!(v1.cand_bi_proj_weight.is_none());
        assert_eq!(v1.cand_fc1_weight.len(), N_EMBD * 4 * N_EMBD);

        // v1 文件按 v2 几何写(5 * n_embd)必须被拒绝,不能被静默接受。
        let error = BidirectionalTransformer::load(&pack(&specs_v2(false), FORMAT)).unwrap_err();
        assert!(
            matches!(&error, ModelError::Geometry(message) if message.contains("cand_fc1.weight")),
            "{error:?}"
        );

        // v2 文件缺 cand_bi_proj 张量必须按缺失张量拒绝。
        let error = BidirectionalTransformer::load(&pack(&specs(false), FORMAT_V2)).unwrap_err();
        assert!(
            matches!(&error, ModelError::MissingTensor(name) if name == "cand_bi_proj.weight"),
            "{error:?}"
        );
    }

    #[test]
    fn v2_rejects_mis_shaped_and_non_finite_pair_projections() {
        // 形状不对:cand_bi_proj.weight 写成一列。
        let mut wrong = specs_v2(false);
        for spec in &mut wrong {
            if spec.name == "cand_bi_proj.weight" {
                spec.cols = N_EMBD / 2;
                spec.values.truncate(spec.rows * spec.cols);
            }
        }
        let error = BidirectionalTransformer::load(&pack(&wrong, FORMAT_V2)).unwrap_err();
        assert!(
            matches!(&error, ModelError::Geometry(message) if message.contains("cand_bi_proj.weight")),
            "{error:?}"
        );

        // 偏置长度不对。
        let mut short_bias = specs_v2(false);
        for spec in &mut short_bias {
            if spec.name == "cand_bi_proj.bias" {
                spec.rows = N_EMBD - 1;
                spec.values.truncate(spec.rows * spec.cols);
            }
        }
        let error = BidirectionalTransformer::load(&pack(&short_bias, FORMAT_V2)).unwrap_err();
        assert!(
            matches!(&error, ModelError::Geometry(message) if message.contains("cand_bi_proj.bias")),
            "{error:?}"
        );

        // 非有限偏置。
        let mut nan = specs_v2(false);
        for spec in &mut nan {
            if spec.name == "cand_bi_proj.bias" {
                spec.values[0] = f32::NAN;
            }
        }
        let error = BidirectionalTransformer::load(&pack(&nan, FORMAT_V2)).unwrap_err();
        assert!(
            matches!(&error, ModelError::Geometry(message) if message.contains("cand_bi_proj.bias")),
            "{error:?}"
        );
    }

    #[test]
    fn corrupted_missing_and_mis_shaped_files_are_rejected() {
        let valid = pack(&specs(false), FORMAT);
        assert!(BidirectionalTransformer::load(&valid).is_ok());

        // 头部损坏。
        assert!(BidirectionalTransformer::load(b"not a safetensors file").is_err());
        assert!(BidirectionalTransformer::load(&valid[..valid.len() - 4]).is_err());

        // 缺张量。
        let mut missing = specs(false);
        missing.retain(|spec| spec.name != "blocks.0.ln2.bias");
        let error = BidirectionalTransformer::load(&pack(&missing, FORMAT)).unwrap_err();
        assert!(
            matches!(&error, ModelError::MissingTensor(name) if name == "blocks.0.ln2.bias"),
            "{error:?}"
        );

        // 形状不符:数据长度一致,只有几何校验能拒绝。
        let mut short = specs(false);
        for spec in &mut short {
            if spec.name == "token.weight" {
                spec.rows -= 1;
                spec.values.truncate(spec.rows * spec.cols);
            }
        }
        let error = BidirectionalTransformer::load(&pack(&short, FORMAT)).unwrap_err();
        assert!(
            matches!(&error, ModelError::Geometry(message) if message.contains("token.weight")),
            "{error:?}"
        );

        // 格式名不对。
        assert!(BidirectionalTransformer::load(&pack(&specs(false), "something-else")).is_err());

        // 非有限权重。
        let mut nan = specs(false);
        for spec in &mut nan {
            if spec.name == "left_proj.bias" {
                spec.values[0] = f32::NAN;
            }
        }
        let error = BidirectionalTransformer::load(&pack(&nan, FORMAT)).unwrap_err();
        assert!(
            matches!(&error, ModelError::Geometry(message) if message.contains("left_proj.bias")),
            "{error:?}"
        );
    }

    #[test]
    fn a_private_context_masks_both_sides() {
        let model = Arc::new(model());
        let texts = ["你好", "好吗"];
        let mut scorer = BidirectionalTransformerScorer::new(Arc::clone(&model), 1);

        let mut private = SurroundingContext::with_right("我", "吗");
        private.private = true;
        let mut unknown = SurroundingContext::with_right("我", "吗");
        unknown.left = lueying_ranking::ContextSide::Unknown;
        unknown.right = lueying_ranking::ContextSide::Unknown;

        let private_batch = scorer.score_request(&request(private, &texts));
        let unknown_batch = scorer.score_request(&request(unknown, &texts));
        let bits = |batch: &ScoreBatch| -> Vec<(u64, [u32; 4])> {
            batch
                .scores
                .iter()
                .map(|(_, evidence)| {
                    (
                        evidence.bidirectional_logit.map(f64::to_bits).unwrap_or(0),
                        evidence.intent_logits.unwrap().map(f32::to_bits),
                    )
                })
                .collect()
        };
        assert_eq!(
            bits(&private_batch),
            bits(&unknown_batch),
            "private input must read exactly like an unknown context"
        );
        assert_eq!(private_batch.completion_status, CompletionStatus::Complete);
    }

    #[test]
    fn a_sentence_start_right_only_request_still_reads_the_right_side() {
        let model = Arc::new(model());
        // RightOnly:左文确认为空,右文有正文。
        let context =
            SurroundingContext::with_right("", "吗你").with_edit_intent(EditIntent::Insert);
        assert_eq!(context.mode(), ContextMode::RightOnly);
        assert!(context.left.is_known_empty());

        let mut scorer = BidirectionalTransformerScorer::new(Arc::clone(&model), 1);
        let batch = scorer.score_request(&request(context, &["你好"]));
        let evidence = batch.scores[0].1;
        assert!(
            evidence.bidirectional_logit.is_some_and(f64::is_finite),
            "句首补词必须真正被评分"
        );
        assert!(evidence.confidence.is_some());

        // 同一左文(空)下换右文,分数必须变:右文确实进入了交互,而不是被
        // `[EMPTY_LEFT]` 短路成常数。
        let other = SurroundingContext::with_right("", "好吗").with_edit_intent(EditIntent::Insert);
        let other_batch = scorer.score_request(&request(other, &["你好"]));
        assert_ne!(
            logits(&batch)[0].to_bits(),
            logits(&other_batch)[0].to_bits()
        );
    }

    #[test]
    fn the_right_side_changes_the_score_counterfactually() {
        let model = Arc::new(model());
        let mut scorer = BidirectionalTransformerScorer::new(Arc::clone(&model), 1);
        let texts = ["你好", "好吗"];
        let first =
            scorer.score_request(&request(SurroundingContext::with_right("我", "吗"), &texts));
        let second =
            scorer.score_request(&request(SurroundingContext::with_right("我", "天"), &texts));
        let a = logits(&first);
        let b = logits(&second);
        for index in 0..texts.len() {
            assert_ne!(
                a[index].to_bits(),
                b[index].to_bits(),
                "candidate {index} ignored the right-hand counterfactual"
            );
            assert!(a[index].is_finite() && b[index].is_finite());
        }
        // 全双向无因果掩码:`[CLS]` 排在右文之前,但它的意图头输出也必须随右文
        // 变化——否则说明注意力被截成了只看向前的因果形式。
        let cls_a = first.scores[0].1.intent_logits.expect("intent");
        let cls_b = second.scores[0].1.intent_logits.expect("intent");
        assert_ne!(
            cls_a.map(f32::to_bits),
            cls_b.map(f32::to_bits),
            "[CLS] must attend to the right-hand text"
        );
    }

    #[test]
    fn evidence_never_pretends_to_be_an_ar_score() {
        let model = Arc::new(model());
        let mut scorer = BidirectionalTransformerScorer::new(Arc::clone(&model), 1);
        let batch = scorer.score_request(&request(
            SurroundingContext::with_right("我", "吗"),
            &["你好", "好q"],
        ));
        for (index, (_, evidence)) in batch.scores.iter().enumerate() {
            assert_eq!(evidence.candidate_logp_sum, None, "candidate {index}");
            assert_eq!(evidence.candidate_tokens, 0, "candidate {index}");
            assert_eq!(evidence.right_logp_sum, None, "candidate {index}");
            assert_eq!(evidence.right_baseline_logp_sum, None, "candidate {index}");
            assert_eq!(evidence.right_tokens, 0, "candidate {index}");
            assert!(evidence.bidirectional_logit.is_some());
            assert!(evidence.intent_logits.is_some());
            assert!(
                evidence
                    .confidence
                    .is_some_and(|value| (0.0..=1.0).contains(&value))
            );
        }
        // 部分未知的候选照常评分,`known_ratio` 是真实比例。
        assert_eq!(batch.scores[1].1.known_ratio, 0.5);
        // 全未知的候选显式未评分。
        let batch = scorer.score_request(&request(
            SurroundingContext::with_right("我", "吗"),
            &["qq"],
        ));
        assert_eq!(batch.scores[0].1.bidirectional_logit, None);
        assert_eq!(batch.scores[0].1.known_ratio, 0.0);
    }

    #[test]
    fn every_intent_and_input_segment_is_part_of_the_encoding() {
        let model = Arc::new(model());
        let mut scorer = BidirectionalTransformerScorer::new(Arc::clone(&model), 1);
        let texts = ["你好"];
        let mut seen = std::collections::BTreeSet::new();
        for intent in [
            EditIntent::Continuation,
            EditIntent::Insert,
            EditIntent::ReplaceSelection,
            EditIntent::LocalCompletion,
        ] {
            let mut request = request(
                SurroundingContext::with_right("我", "吗").with_edit_intent(intent),
                &texts,
            );
            request.edit_intent = intent;
            request.input_raw = "nihao".to_owned();
            let batch = scorer.score_request(&request);
            let evidence = batch.scores[0].1;
            assert!(
                seen.insert(evidence.bidirectional_logit.unwrap().to_bits()),
                "intent {intent:?} did not move the score"
            );
            // 意图头的四项 logits 随 `intent.weight` 一起变化。
            assert!(
                evidence
                    .intent_logits
                    .unwrap()
                    .iter()
                    .all(|value| value.is_finite())
            );
        }
        // 击键串段也参与编码。
        let without =
            scorer.score_request(&request(SurroundingContext::with_right("我", "吗"), &texts));
        let mut with = request(SurroundingContext::with_right("我", "吗"), &texts);
        with.input_raw = "nihao".to_owned();
        let with = scorer.score_request(&with);
        assert_ne!(logits(&without)[0].to_bits(), logits(&with)[0].to_bits());
    }

    #[test]
    fn the_budget_truncates_candidates_and_trie_nodes_in_order() {
        let model = Arc::new(model());
        let mut scorer = BidirectionalTransformerScorer::new(model, 1);

        let mut limited = request(
            SurroundingContext::with_right("我", "吗"),
            &["你好", "好吗", "我吗"],
        );
        limited.budget = ScoreBudget {
            max_candidates: 2,
            ..limited.budget
        };
        let batch = scorer.score_request(&limited);
        assert_eq!(batch.scores.len(), 2);
        assert_eq!(batch.scores[0].0, CandidateId(0));
        assert_eq!(batch.scores[1].0, CandidateId(1));
        assert_eq!(batch.completion_status, CompletionStatus::PartialBudget);

        // 「你好」占「你」「你好」两个节点;「好吗」只剩一个位置。
        let mut trie = request(
            SurroundingContext::with_right("我", "吗"),
            &["你好", "好吗"],
        );
        trie.budget = ScoreBudget {
            max_trie_nodes: 2,
            ..trie.budget
        };
        let batch = scorer.score_request(&trie);
        assert_eq!(batch.scores.len(), 1);
        assert_eq!(batch.completion_status, CompletionStatus::PartialBudget);
        // 读不了的候选不展开 Trie,但仍占一个候选位。
        let mut unknown = request(
            SurroundingContext::with_right("我", "吗"),
            &["qq", "你好", "好吗"],
        );
        unknown.budget = ScoreBudget {
            max_candidates: 2,
            max_trie_nodes: 2,
            ..unknown.budget
        };
        let batch = scorer.score_request(&unknown);
        assert_eq!(batch.scores.len(), 2);
        assert_eq!(batch.scores[0].1.bidirectional_logit, None);
        assert!(batch.scores[1].1.bidirectional_logit.is_some());
    }

    #[test]
    fn the_batch_passes_the_strict_ranking_validation() {
        let model = Arc::new(model());
        let mut scorer = BidirectionalTransformerScorer::new(model, 7);
        let texts = ["你好", "好吗", "我吗"];
        let request = request(SurroundingContext::with_right("我", "吗"), &texts);
        let pool = pool_for(&texts);
        let batch = scorer.score_request(&request);
        assert_eq!(batch.validate(&request.frame_identity, &pool), Ok(()));
        assert_eq!(batch.model_revision, 7);
    }

    #[test]
    fn a_zero_revision_reports_unavailable_without_outputs() {
        let model = Arc::new(model());
        let mut scorer = BidirectionalTransformerScorer::new(model, 0);
        let batch = scorer.score_request(&request(
            SurroundingContext::with_right("我", "吗"),
            &["你好", "qq"],
        ));
        assert_eq!(batch.model_revision, 0);
        assert_eq!(batch.completion_status, CompletionStatus::Unavailable);
        for (_, evidence) in &batch.scores {
            assert_eq!(evidence.bidirectional_logit, None);
            assert_eq!(evidence.intent_logits, None);
            assert_eq!(evidence.confidence, None);
            assert!(!evidence.has_model_outputs());
        }
    }

    #[test]
    fn scoring_is_deterministic_across_instances() {
        let request = request(
            SurroundingContext::with_right("我们", "吗你好"),
            &["你好", "好吗"],
        );
        let mut first = BidirectionalTransformerScorer::new(Arc::new(model()), 1);
        let mut second = BidirectionalTransformerScorer::new(Arc::new(model()), 1);
        let a = first.score_request(&request);
        let b = second.score_request(&request);
        assert_eq!(a, b);
        // 同一实例重复评分也必须同样稳定。
        assert_eq!(a, first.score_request(&request));
    }

    #[test]
    fn geometry_bounds_are_rejected_before_any_tensor_is_read() {
        let base = BidirectionalConfig {
            vocab: 14,
            n_layer: 1,
            n_head: 2,
            n_embd: 16,
            d_ff: 16,
            max_context_len: 32,
            max_cand_len: 8,
            left_window: DEFAULT_LEFT_WINDOW,
            right_window: DEFAULT_RIGHT_WINDOW,
            input_window: DEFAULT_INPUT_WINDOW,
            d_cross: 0,
        };
        assert!(base.check().is_ok());
        for broken in [
            BidirectionalConfig { vocab: 0, ..base },
            BidirectionalConfig {
                n_layer: 13,
                ..base
            },
            BidirectionalConfig { n_head: 0, ..base },
            BidirectionalConfig { n_head: 5, ..base },
            BidirectionalConfig { n_embd: 8, ..base },
            BidirectionalConfig { d_ff: 4096, ..base },
            BidirectionalConfig {
                max_context_len: 4,
                ..base
            },
            BidirectionalConfig {
                max_cand_len: 1,
                ..base
            },
        ] {
            assert!(broken.check().is_err(), "{broken:?}");
        }

        // v3 的窗口总和约束只在 d_cross > 0 时生效,旧几何不受影响。
        let v3 = BidirectionalConfig {
            max_context_len: 124,
            d_cross: D_CROSS,
            left_window: LEFT_WINDOW_V3,
            right_window: RIGHT_WINDOW_V3,
            input_window: INPUT_WINDOW_V3,
            ..base
        };
        assert_eq!(
            v3.left_window + v3.right_window + v3.input_window + 4,
            v3.max_context_len
        );
        assert!(v3.check().is_ok());
        for broken in [
            BidirectionalConfig {
                max_context_len: v3.max_context_len - 1,
                ..v3
            },
            BidirectionalConfig { d_cross: 8, ..v3 },
            BidirectionalConfig { d_cross: 129, ..v3 },
            BidirectionalConfig {
                left_window: 0,
                ..v3
            },
            BidirectionalConfig {
                input_window: 0,
                ..v3
            },
        ] {
            assert!(broken.check().is_err(), "{broken:?}");
        }
    }
}
