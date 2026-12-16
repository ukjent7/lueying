//! Phase 8:纯 Rust 双向/填空判别模型与评分器。
//!
//! 规格 5.8 要求模型输入独立包含四段:
//!
//! ```text
//! [LEFT]       可靠左文
//! [INPUT]      击键与读音特征
//! [CANDIDATE]  候选
//! [RIGHT]      可靠右文
//! ```
//!
//! 再加 [`EditIntent`] 说明这次编辑是普通续写、句中插入、选区替换还是局部补全。
//! 本模块只用标准库,零外部运行时依赖,纯 CPU 且完全确定:同一输入永远得到同一
//! 组比特,便于逐位对照与离线评测。
//!
//! 三条硬约束:
//!
//! * **选区替换**:被替换的选区文本不属于右文。调用方只能用
//!   [`SurroundingContext::for_replacement`] 传「选区之后」的真实右文;
//!   私密输入直接屏蔽两侧正文。
//! * **绝不冒充 AR**:输出只填 `bidirectional_logit`、`intent_logits` 与
//!   `confidence`,`candidate_logp_sum` / `right_logp_sum` 永远是 `None`。
//!   双向判别分要经 [`lueying_ranking::Calibrator`] 的**独立**双向校准器
//!   ([`lueying_ranking::RankFusion::bidirectional_calibrator`]) 才能参与排序。
//! * **预算语义与 [`crate::NeuralScorer`] 完全一致**:候选数与 Trie 节点数按同一
//!   顺序截断,超出即 `PartialBudget`,绝不悄悄多算。
//!
//! 模型文件是固定小端二进制:魔数 [`MODEL_MAGIC`]、格式版本、词表/特征桶规模、
//! 四段输入权重、编辑意图偏置、左右×候选双向交互权重、意图四分类头权重,末尾
//! 一个 FNV-1a 64 位校验和。解码严格校验长度、版本、边界、权重有限值与校验和,
//! 任何截断或篡改都立即拒绝。

use std::sync::Arc;

use lueying_ranking::{
    CompletionStatus, EditIntent, ModelCapabilities, ModelEvidence, ScoreBatch, ScoreCandidate,
    ScoreRequest, SurroundingContext,
};

use crate::scorer::{trie_add, trie_cost};

/// 模型文件魔数。四个字节固定,大小端无关。
pub const MODEL_MAGIC: [u8; 4] = *b"LYBD";
/// 当前支持的格式版本。任何字段顺序变化都必须提升它。
pub const MODEL_FORMAT_VERSION: u32 = 1;
/// 词表条目上限。超出即认为文件不可信,直接拒绝。
pub const MAX_VOCABULARY: usize = 8192;
/// 四段输入的特征桶上限。
pub const MAX_FEATURE_BUCKETS: u32 = 4096;
/// 左右×候选交互桶上限。
pub const MAX_INTERACTION_BUCKETS: u32 = 4096;
/// 意图四分类头的类别数,顺序由 [`EditIntent::index`] 固定。
pub const INTENT_CLASSES: usize = 4;
/// 意图头使用的意图特征数。
pub const INTENT_FEATURES: usize = 4;
/// 默认特征桶数。
pub const DEFAULT_FEATURE_BUCKETS: u32 = 64;
/// 默认交互桶数。
pub const DEFAULT_INTERACTION_BUCKETS: u32 = 96;

/// 固定头长度:魔数 + 版本 + 两个桶数 + 词表长度 + 5 个段偏置 + 4 个意图偏置。
const FIXED_HEADER_BYTES: usize = 4 + 4 + 4 + 4 + 4 + 5 * 4 + INTENT_CLASSES * 4;
/// 末尾校验和长度。
const CHECKSUM_BYTES: usize = 8;
/// 一个词表条目:`char` 标量 + 特征桶。
const VOCAB_ENTRY_BYTES: usize = 8;

/// 四段输入各自的偏置,外加一个交互项偏置。
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct SegmentBias {
    left: f32,
    input: f32,
    candidate: f32,
    right: f32,
    interaction: f32,
}

impl SegmentBias {
    fn as_array(&self) -> [f32; 5] {
        [
            self.left,
            self.input,
            self.candidate,
            self.right,
            self.interaction,
        ]
    }

    fn from_array(values: [f32; 5]) -> Self {
        Self {
            left: values[0],
            input: values[1],
            candidate: values[2],
            right: values[3],
            interaction: values[4],
        }
    }

    fn iter(&self) -> impl Iterator<Item = f32> {
        self.as_array().into_iter()
    }
}

/// 模型文件不合法。
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BidirectionalModelError {
    /// 文件比声明的结构短。
    Truncated { expected: usize, found: usize },
    /// 解析完声明的结构后还有多余字节。
    TrailingBytes { expected: usize, found: usize },
    /// 魔数不符。
    InvalidMagic { found: [u8; 4] },
    /// 格式版本不受支持。
    UnsupportedVersion { found: u32, supported: u32 },
    /// 桶数越界(0 或超过上限)。
    BucketCountOutOfRange {
        field: &'static str,
        value: u32,
        max: u32,
    },
    /// 词表条目数超过上限。
    VocabularyTooLarge { found: u32, max: usize },
    /// 词表没有严格按字符升序排列(重复也算)。
    VocabularyNotSorted { index: usize },
    /// 词表里的 `char` 标量不是合法 Unicode。
    VocabularyInvalidChar { index: usize, scalar: u32 },
    /// 词表里的特征桶越界。
    VocabularyBucketOutOfRange { index: usize, bucket: u32 },
    /// 权重不是有限值。
    NonFiniteWeight { field: &'static str, index: usize },
    /// 校验和不符:文件被截断或篡改。
    ChecksumMismatch { expected: u64, found: u64 },
}

impl std::fmt::Display for BidirectionalModelError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated { expected, found } => {
                write!(
                    formatter,
                    "双向模型被截断:需要 {expected} 字节,只有 {found}"
                )
            }
            Self::TrailingBytes { expected, found } => {
                write!(formatter, "双向模型尾部有多余字节:{expected} vs {found}")
            }
            Self::InvalidMagic { found } => write!(formatter, "双向模型魔数不符: {found:?}"),
            Self::UnsupportedVersion { found, supported } => write!(
                formatter,
                "双向模型格式 {found} 不受支持(只支持 {supported})"
            ),
            Self::BucketCountOutOfRange { field, value, max } => {
                write!(formatter, "双向模型 {field}={value} 越界(1..={max})")
            }
            Self::VocabularyTooLarge { found, max } => {
                write!(formatter, "双向模型词表 {found} 条,超过上限 {max}")
            }
            Self::VocabularyNotSorted { index } => {
                write!(formatter, "双向模型词表第 {index} 条没有严格升序")
            }
            Self::VocabularyInvalidChar { index, scalar } => {
                write!(
                    formatter,
                    "双向模型词表第 {index} 条标量 {scalar} 不是 Unicode"
                )
            }
            Self::VocabularyBucketOutOfRange { index, bucket } => {
                write!(formatter, "双向模型词表第 {index} 条特征桶 {bucket} 越界")
            }
            Self::NonFiniteWeight { field, index } => {
                write!(formatter, "双向模型 {field}[{index}] 不是有限值")
            }
            Self::ChecksumMismatch { expected, found } => write!(
                formatter,
                "双向模型校验和不符:声明 {expected:016x},实际 {found:016x}"
            ),
        }
    }
}

impl std::error::Error for BidirectionalModelError {}

/// 一次双向判别打分的完整输入。四段分开传入,禁止拼接成一个字符串。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BidirectionalInput<'a> {
    /// `[LEFT]` 可靠左文。
    pub left: &'a str,
    /// `[INPUT]` 击键与读音特征。
    pub input_raw: &'a str,
    /// `[CANDIDATE]` 候选文本。
    pub candidate: &'a str,
    /// `[RIGHT]` 可靠右文。选区替换时这里只能是选区之后的真实正文。
    pub right: &'a str,
    /// 本次编辑意图。
    pub intent: EditIntent,
}

/// 一条候选的双向判别结果。
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct BidirectionalScore {
    /// 双向联合 logit。**不是** AR 对数概率,只能经双向专用校准器解释。
    pub logit: f64,
    /// 模型自身的判别概率(`sigmoid(logit)`)。
    pub probability: f32,
    /// 意图四分类 logits,顺序为 [`EditIntent::index`]。
    pub intent_logits: [f32; 4],
}

/// 纯 CPU、确定性的双向/填空判别模型。
#[derive(Clone, Debug, PartialEq)]
pub struct BidirectionalModel {
    /// 严格按字符升序的词表:`char` 标量 → 特征桶。
    vocab: Vec<(char, u32)>,
    feature_buckets: u32,
    interaction_buckets: u32,
    bias: SegmentBias,
    intent_bias: [f32; INTENT_CLASSES],
    left: Vec<f32>,
    input: Vec<f32>,
    candidate: Vec<f32>,
    right: Vec<f32>,
    left_right: Vec<f32>,
    intent_head: [[f32; INTENT_FEATURES]; INTENT_CLASSES],
}

impl BidirectionalModel {
    /// 固定参考模型:一段常见汉字词表 + 由 FNV-1a 决定的确定性权重。
    ///
    /// 没有任何随机数或时钟参与,两个进程、两次运行得到同一份字节。T20B 的
    /// 离线训练导出接口只需产出同格式的 `encode()` 结果。
    pub fn deterministic() -> Self {
        // 覆盖面:人称、助词、常见实词、句中插入与替换评测用语。
        const VOCABULARY: &str = "我喜欢你好的天气吗他们这那是计算结果如下中文输入法测试\
候选词句首补插替局部完成坦白说家电多少啊爱生活讨厌真棒我们先去看电影吧今天下午开会时间地点\
已经确定请在群里回复确认收到谢谢大家";
        Self::with_vocabulary(
            VOCABULARY.chars(),
            DEFAULT_FEATURE_BUCKETS,
            DEFAULT_INTERACTION_BUCKETS,
        )
    }

    /// 用给定字符集构造确定性模型。
    ///
    /// 字符先排序去重,再按 [`MAX_VOCABULARY`] 截断;桶数被钳到
    /// `1..=`[`MAX_FEATURE_BUCKETS`] / [`MAX_INTERACTION_BUCKETS`]。权重全部由
    /// 角色盐值与下标经 FNV-1a 决定,因此完全可复现。
    pub fn with_vocabulary(
        chars: impl IntoIterator<Item = char>,
        feature_buckets: u32,
        interaction_buckets: u32,
    ) -> Self {
        let feature_buckets = feature_buckets.clamp(1, MAX_FEATURE_BUCKETS);
        let interaction_buckets = interaction_buckets.clamp(1, MAX_INTERACTION_BUCKETS);
        let mut chars: Vec<char> = chars.into_iter().collect();
        chars.sort_unstable();
        chars.dedup();
        chars.truncate(MAX_VOCABULARY);
        let vocab: Vec<(char, u32)> = chars
            .into_iter()
            .map(|ch| {
                let bucket =
                    (fnv1a64(&(ch as u32).to_le_bytes()) % u64::from(feature_buckets)) as u32;
                (ch, bucket)
            })
            .collect();
        let weights = |salt: u64, scale: f32| -> Vec<f32> {
            (0..feature_buckets as usize)
                .map(|index| deterministic_weight(salt, index) * scale)
                .collect()
        };
        let intent_head: [[f32; INTENT_FEATURES]; INTENT_CLASSES] = std::array::from_fn(|class| {
            std::array::from_fn(|slot| {
                deterministic_weight(0x1BD, class * INTENT_FEATURES + slot) * 0.25
            })
        });
        Self {
            vocab,
            feature_buckets,
            interaction_buckets,
            bias: SegmentBias::default(),
            // 四种意图必须给出可区分的偏置,否则「意图」没有进入判别式。
            intent_bias: [0.0, 0.5, 0.25, -0.5],
            left: weights(0x11D, 0.35),
            input: weights(0x12D, 0.5),
            candidate: weights(0x13D, 0.75),
            right: weights(0x14D, 0.5),
            left_right: (0..interaction_buckets as usize)
                .map(|index| deterministic_weight(0x15D, index) * 1.5)
                .collect(),
            intent_head,
        }
    }

    /// 四段输入的特征桶数量上限。
    pub fn feature_buckets(&self) -> u32 {
        self.feature_buckets
    }

    /// 左右×候选交互桶数量上限。
    pub fn interaction_buckets(&self) -> u32 {
        self.interaction_buckets
    }

    /// 词表条目数。
    pub fn vocabulary_len(&self) -> usize {
        self.vocab.len()
    }

    /// 模型是否认识这个字符。
    pub fn knows(&self, ch: char) -> bool {
        self.vocab
            .binary_search_by_key(&ch, |(known, _)| *known)
            .is_ok()
    }

    /// 模型认识的字占候选总字数的比例;空文本为 0。
    pub fn known_ratio(&self, text: &str) -> f32 {
        let mut total = 0u32;
        let mut known = 0u32;
        for ch in text.chars() {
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

    /// 候选是否可编码:非空且至少认识一个字。
    pub fn scorable(&self, text: &str) -> bool {
        !text.is_empty() && self.known_ratio(text) > 0.0
    }

    /// 序列化为固定小端二进制,末尾 8 字节是覆盖前面的 FNV-1a 64 位校验和。
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::with_capacity(self.encoded_len());
        bytes.extend_from_slice(&MODEL_MAGIC);
        bytes.extend_from_slice(&MODEL_FORMAT_VERSION.to_le_bytes());
        bytes.extend_from_slice(&self.feature_buckets.to_le_bytes());
        bytes.extend_from_slice(&self.interaction_buckets.to_le_bytes());
        bytes.extend_from_slice(&(self.vocab.len() as u32).to_le_bytes());
        for bias in self.bias.iter() {
            bytes.extend_from_slice(&bias.to_le_bytes());
        }
        for bias in self.intent_bias {
            bytes.extend_from_slice(&bias.to_le_bytes());
        }
        for (ch, bucket) in &self.vocab {
            bytes.extend_from_slice(&(*ch as u32).to_le_bytes());
            bytes.extend_from_slice(&bucket.to_le_bytes());
        }
        for weights in [&self.left, &self.input, &self.candidate, &self.right] {
            for weight in weights {
                bytes.extend_from_slice(&weight.to_le_bytes());
            }
        }
        for weight in &self.left_right {
            bytes.extend_from_slice(&weight.to_le_bytes());
        }
        for class in &self.intent_head {
            for weight in class {
                bytes.extend_from_slice(&weight.to_le_bytes());
            }
        }
        let checksum = fnv1a64(&bytes);
        bytes.extend_from_slice(&checksum.to_le_bytes());
        bytes
    }

    /// 序列化后的总字节数。
    pub fn encoded_len(&self) -> usize {
        FIXED_HEADER_BYTES
            + self.vocab.len() * VOCAB_ENTRY_BYTES
            + 4 * self.feature_buckets as usize * 4
            + self.interaction_buckets as usize * 4
            + INTENT_CLASSES * INTENT_FEATURES * 4
            + CHECKSUM_BYTES
    }

    /// 从固定二进制格式解码。任何截断、篡改、`NaN` 或越界都立即拒绝。
    pub fn decode(bytes: &[u8]) -> Result<Self, BidirectionalModelError> {
        if bytes.len() < FIXED_HEADER_BYTES + CHECKSUM_BYTES {
            return Err(BidirectionalModelError::Truncated {
                expected: FIXED_HEADER_BYTES + CHECKSUM_BYTES,
                found: bytes.len(),
            });
        }
        let (body, checksum) = bytes.split_at(bytes.len() - CHECKSUM_BYTES);
        let declared = u64::from_le_bytes(
            checksum
                .try_into()
                .expect("checksum slice is exactly 8 bytes"),
        );
        let found = fnv1a64(body);
        if found != declared {
            return Err(BidirectionalModelError::ChecksumMismatch {
                expected: declared,
                found,
            });
        }
        let magic: [u8; 4] = body[..4].try_into().expect("magic slice is 4 bytes");
        if magic != MODEL_MAGIC {
            return Err(BidirectionalModelError::InvalidMagic { found: magic });
        }
        let mut reader = Reader { bytes: body, at: 4 };
        let version = reader.u32()?;
        if version != MODEL_FORMAT_VERSION {
            return Err(BidirectionalModelError::UnsupportedVersion {
                found: version,
                supported: MODEL_FORMAT_VERSION,
            });
        }
        let feature_buckets = reader.u32()?;
        if feature_buckets == 0 || feature_buckets > MAX_FEATURE_BUCKETS {
            return Err(BidirectionalModelError::BucketCountOutOfRange {
                field: "feature_buckets",
                value: feature_buckets,
                max: MAX_FEATURE_BUCKETS,
            });
        }
        let interaction_buckets = reader.u32()?;
        if interaction_buckets == 0 || interaction_buckets > MAX_INTERACTION_BUCKETS {
            return Err(BidirectionalModelError::BucketCountOutOfRange {
                field: "interaction_buckets",
                value: interaction_buckets,
                max: MAX_INTERACTION_BUCKETS,
            });
        }
        let vocabulary_len = reader.u32()?;
        if vocabulary_len as usize > MAX_VOCABULARY {
            return Err(BidirectionalModelError::VocabularyTooLarge {
                found: vocabulary_len,
                max: MAX_VOCABULARY,
            });
        }
        let mut biases = [0f32; 5];
        for (index, slot) in biases.iter_mut().enumerate() {
            *slot = reader.f32("bias", index)?;
        }
        let intent_bias = reader.f32_array::<INTENT_CLASSES>("intent_bias")?;
        let mut vocab: Vec<(char, u32)> = Vec::with_capacity(vocabulary_len as usize);
        for index in 0..vocabulary_len as usize {
            let scalar = reader.u32()?;
            let ch = char::from_u32(scalar)
                .ok_or(BidirectionalModelError::VocabularyInvalidChar { index, scalar })?;
            let bucket = reader.u32()?;
            if bucket >= feature_buckets {
                return Err(BidirectionalModelError::VocabularyBucketOutOfRange { index, bucket });
            }
            if let Some((previous, _)) = vocab.last()
                && ch <= *previous
            {
                return Err(BidirectionalModelError::VocabularyNotSorted { index });
            }
            vocab.push((ch, bucket));
        }
        let left = reader.weights("left", feature_buckets as usize)?;
        let input = reader.weights("input", feature_buckets as usize)?;
        let candidate = reader.weights("candidate", feature_buckets as usize)?;
        let right = reader.weights("right", feature_buckets as usize)?;
        let left_right = reader.weights("left_right", interaction_buckets as usize)?;
        let mut intent_head = [[0f32; INTENT_FEATURES]; INTENT_CLASSES];
        for row in intent_head.iter_mut() {
            *row = reader.f32_array::<INTENT_FEATURES>("intent_head")?;
        }
        if reader.at != body.len() {
            return Err(BidirectionalModelError::TrailingBytes {
                expected: reader.at,
                found: body.len(),
            });
        }
        // 长度必须与布局完全吻合:少一个字节就是截断,多一个字节就是脏数据。
        let model = Self {
            vocab,
            feature_buckets,
            interaction_buckets,
            bias: SegmentBias::from_array(biases),
            intent_bias,
            left,
            input,
            candidate,
            right,
            left_right,
            intent_head,
        };
        let expected = model.encoded_len();
        if bytes.len() != expected {
            return Err(if bytes.len() < expected {
                BidirectionalModelError::Truncated {
                    expected,
                    found: bytes.len(),
                }
            } else {
                BidirectionalModelError::TrailingBytes {
                    expected,
                    found: bytes.len(),
                }
            });
        }
        Ok(model)
    }

    /// 给一条候选打双向判别分。
    ///
    /// 四段输入各自成集成桶,段内按桶序累加(排序后),因此累加顺序与输入顺序
    /// 无关、与哈希表迭代顺序无关:同一个输入永远得到同一组比特。
    pub fn score(&self, input: &BidirectionalInput<'_>) -> BidirectionalScore {
        let left = self.text_features(input.left, SALT_LEFT);
        let input_features = self.keystroke_features(input.input_raw);
        let candidate = self.text_features(input.candidate, SALT_CANDIDATE);
        let right = self.text_features(input.right, SALT_RIGHT);

        let left_score = segment_score(&left, &self.left, self.bias.left);
        let input_score = segment_score(&input_features, &self.input, self.bias.input);
        let candidate_score = segment_score(&candidate, &self.candidate, self.bias.candidate);
        let right_score = segment_score(&right, &self.right, self.bias.right);
        let interaction = self.interaction(&left, &right, &candidate);

        let logit = f64::from(left_score)
            + f64::from(input_score)
            + f64::from(candidate_score)
            + f64::from(right_score)
            + f64::from(interaction)
            + f64::from(self.intent_bias[input.intent.index()]);
        let intent_features = Self::intent_features(input, &left, &input_features, &right);
        let intent_logits = self.intent_logits(&intent_features);
        BidirectionalScore {
            logit,
            probability: sigmoid(logit),
            intent_logits,
        }
    }

    /// 正文一段的特征桶序列(未排序;统计时再排序)。
    ///
    /// 词表外的字不贡献特征:模型没学过它,不能假装它参与判别。击键侧不走
    /// 这条路径(见 [`Self::keystroke_features`])。
    fn text_features(&self, text: &str, salt: u64) -> Vec<u32> {
        let mut buckets = Vec::with_capacity(text.chars().count());
        for (position, ch) in text.chars().enumerate() {
            let Ok(index) = self.vocab.binary_search_by_key(&ch, |(known, _)| *known) else {
                continue;
            };
            let (_, bucket) = self.vocab[index];
            buckets.push(position_bucket(
                salt,
                position,
                bucket,
                self.feature_buckets,
            ));
        }
        buckets
    }

    /// `[INPUT]` 击键与读音特征。
    ///
    /// 击键串本来就是 ASCII 字母或双拼码,**不能**用汉字词表筛:否则任何击键
    /// 都变成零特征,`[INPUT]` 段就形同虚设。这里直接按字符标量入桶。
    fn keystroke_features(&self, text: &str) -> Vec<u32> {
        let mut buckets = Vec::with_capacity(text.chars().count());
        for (position, ch) in text.chars().enumerate() {
            buckets.push(position_bucket(
                SALT_INPUT,
                position,
                ch as u32,
                self.feature_buckets,
            ));
        }
        buckets
    }

    /// 左右×候选的双向交互项。
    ///
    /// 桶下标由「左文签名 + 右文特征 + 候选特征」共同决定,所以同一份左文与
    /// 输入在不同右文下会给同一个候选不同的分:这就是右文的反事实影响。
    ///
    /// 句首场景(`RightOnly`,左文确认为空)没有左文特征,但右文与候选都在:
    /// 此时用固定的句首签名 `0`,右文×候选交互照常计算,句首补词也能响应右文。
    /// 只有右文或候选为空时才只返回交互偏置,不编造交互。
    fn interaction(&self, left: &[u32], right: &[u32], candidate: &[u32]) -> f32 {
        if right.is_empty() || candidate.is_empty() {
            return self.bias.interaction;
        }
        let left_signature = if left.is_empty() { 0 } else { signature(left) };
        let mut sum = 0f32;
        let mut count = 0f32;
        for &right_bucket in right {
            for &candidate_bucket in candidate {
                let mut hasher = Fnv1a64::new(SALT_INTERACTION);
                hasher.write(&left_signature.to_le_bytes());
                hasher.write(&right_bucket.to_le_bytes());
                hasher.write(&candidate_bucket.to_le_bytes());
                let index = (hasher.finish() % u64::from(self.interaction_buckets)) as usize;
                sum += self.left_right[index];
                count += 1.0;
            }
        }
        self.bias.interaction + sum / count
    }

    fn intent_features(
        input: &BidirectionalInput<'_>,
        left: &[u32],
        input_features: &[u32],
        right: &[u32],
    ) -> [f32; INTENT_FEATURES] {
        let present = |value: bool| if value { 1.0 } else { 0.0 };
        let candidate_chars = input.candidate.chars().count() as f32;
        [
            present(!left.is_empty()),
            present(!input_features.is_empty()),
            present(!right.is_empty()),
            (candidate_chars / 8.0).min(1.0),
        ]
    }

    fn intent_logits(&self, features: &[f32; INTENT_FEATURES]) -> [f32; INTENT_CLASSES] {
        std::array::from_fn(|class| {
            let mut logit = self.intent_bias[class];
            for (slot, feature) in features.iter().enumerate() {
                logit += self.intent_head[class][slot] * feature;
            }
            logit
        })
    }
}

/// 读取固定布局的游标。
struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn take<const N: usize>(&mut self) -> Result<[u8; N], BidirectionalModelError> {
        let end = self.at + N;
        let slice = self
            .bytes
            .get(self.at..end)
            .ok_or(BidirectionalModelError::Truncated {
                expected: end,
                found: self.bytes.len(),
            })?;
        self.at = end;
        Ok(slice.try_into().expect("slice has N bytes"))
    }

    fn u32(&mut self) -> Result<u32, BidirectionalModelError> {
        Ok(u32::from_le_bytes(self.take::<4>()?))
    }

    fn f32(&mut self, field: &'static str, index: usize) -> Result<f32, BidirectionalModelError> {
        let value = f32::from_le_bytes(self.take::<4>()?);
        if value.is_finite() {
            Ok(value)
        } else {
            Err(BidirectionalModelError::NonFiniteWeight { field, index })
        }
    }

    fn f32_array<const N: usize>(
        &mut self,
        field: &'static str,
    ) -> Result<[f32; N], BidirectionalModelError> {
        let mut values = [0f32; N];
        for (index, slot) in values.iter_mut().enumerate() {
            *slot = self.f32(field, index)?;
        }
        Ok(values)
    }

    fn weights(
        &mut self,
        field: &'static str,
        count: usize,
    ) -> Result<Vec<f32>, BidirectionalModelError> {
        let mut values = Vec::with_capacity(count);
        for index in 0..count {
            values.push(self.f32(field, index)?);
        }
        Ok(values)
    }
}

/// 位置 + 取值 → 特征桶。位置入哈希:同样一个字在句首和句末的证据不同。
fn position_bucket(salt: u64, position: usize, value: u32, buckets: u32) -> u32 {
    let mut hasher = Fnv1a64::new(salt);
    hasher.write(&(position.min(7) as u64).to_le_bytes());
    hasher.write(&value.to_le_bytes());
    (hasher.finish() % u64::from(buckets)) as u32
}

/// 段内得分:桶权重均值 + 段偏置。空段只返回偏置。
fn segment_score(buckets: &[u32], weights: &[f32], bias: f32) -> f32 {
    if buckets.is_empty() {
        return bias;
    }
    let mut buckets = buckets.to_vec();
    buckets.sort_unstable();
    let mut sum = 0f32;
    for bucket in &buckets {
        sum += weights[*bucket as usize];
    }
    bias + sum / buckets.len() as f32
}

/// 一组特征桶的稳定签名(用于交互桶的左侧键)。
fn signature(buckets: &[u32]) -> u64 {
    let mut hasher = Fnv1a64::new(SALT_LEFT_SIGNATURE);
    for bucket in buckets {
        hasher.write(&bucket.to_le_bytes());
    }
    hasher.finish()
}

const SALT_LEFT: u64 = 0x10;
const SALT_INPUT: u64 = 0x20;
const SALT_CANDIDATE: u64 = 0x30;
const SALT_RIGHT: u64 = 0x40;
const SALT_INTERACTION: u64 = 0x50;
const SALT_LEFT_SIGNATURE: u64 = 0x60;

/// FNV-1a 64 位偏移基与质数。
const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

/// 增量 FNV-1a 64 位散列。
struct Fnv1a64 {
    state: u64,
}

impl Fnv1a64 {
    fn new(seed: u64) -> Self {
        Self {
            state: FNV_OFFSET ^ seed,
        }
    }

    fn write(&mut self, bytes: &[u8]) {
        for byte in bytes {
            self.state ^= u64::from(*byte);
            self.state = self.state.wrapping_mul(FNV_PRIME);
        }
    }

    fn finish(&self) -> u64 {
        self.state
    }
}

/// 一次性 FNV-1a 64 位散列。
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut hasher = Fnv1a64::new(0);
    hasher.write(bytes);
    hasher.finish()
}

/// 由角色盐值与下标决定一个 `[-1, 1]` 区间的权重。
fn deterministic_weight(salt: u64, index: usize) -> f32 {
    let mut hasher = Fnv1a64::new(salt);
    hasher.write(&(index as u64).to_le_bytes());
    let step = (hasher.finish() % 2049) as i32 - 1024;
    step as f32 / 1024.0
}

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

/// 一个会话独占的双向/填空评分服务。
///
/// 模型权重只读,多个会话共享同一份 [`BidirectionalModel`];本服务没有可变的
/// 推理工作区,`score_request` 仍然要求 `&mut self` 只是为了与 [`crate::NeuralScorer`]
/// 的调用形状一致。
pub struct BidirectionalScorer {
    model: Arc<BidirectionalModel>,
    model_revision: u64,
}

impl BidirectionalScorer {
    /// `model_revision` 必须非 0;为 0 时只返回未评分证据并标记
    /// [`CompletionStatus::Unavailable`],不伪装任何分数。
    pub fn new(model: Arc<BidirectionalModel>, model_revision: u64) -> Self {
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
    pub fn model(&self) -> &BidirectionalModel {
        &self.model
    }

    /// 评分一个请求。返回顺序与请求的候选顺序一致,超出预算的尾项不返回。
    ///
    /// 输入段的取值规则固定:
    ///
    /// * `[LEFT]` / `[RIGHT]`:私密输入一律为空;**未知右文与确认为空的右文都不产生
    ///   右文特征**;`ScoreBudget::allow_right_context` 为假时本帧不看右文。
    /// * `[INPUT]`:调用方给的原始击键串([`ScoreRequest::input_raw`])。
    /// * `[CANDIDATE]`:候选文本;一个认识的字都没有的候选显式返回未评分。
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
            ""
        } else {
            request.context.left_text()
        };
        let right = if private
            || !request.budget.allow_right_context
            || !has_usable_right(&request.context)
        {
            ""
        } else {
            request.context.right.non_empty().unwrap_or("")
        };
        let input_raw = request.input_raw.as_str();
        let intent = request.edit_intent;

        let mut scores = Vec::with_capacity(selected.len());
        for candidate in selected {
            let known_ratio = self.model.known_ratio(&candidate.text);
            let evidence = if self.model.scorable(&candidate.text) {
                let scored = self.model.score(&BidirectionalInput {
                    left,
                    input_raw,
                    candidate: &candidate.text,
                    right,
                    intent,
                });
                // 只填双向/意图分项:AR 的两个累计对数概率与 token 数保持缺失,
                // 绝不把 bidirectional_logit 冒充成 AR 对数概率。
                ModelEvidence {
                    bidirectional_logit: Some(scored.logit),
                    intent_logits: Some(scored.intent_logits),
                    confidence: Some(scored.probability),
                    known_ratio,
                    bidirectional_known_ratio: Some(known_ratio),
                    ..ModelEvidence::default()
                }
            } else {
                ModelEvidence::unscored(known_ratio)
            };
            scores.push((candidate.id, evidence));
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
        let mut prefixes: std::collections::HashSet<&str> = std::collections::HashSet::new();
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

/// 右文是否可以参与本帧:未知与确认为空都不行。
fn has_usable_right(context: &SurroundingContext) -> bool {
    context.right.non_empty().is_some()
}

/// 便于调用方在日志里标注模型能力。
impl std::fmt::Debug for BidirectionalScorer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("BidirectionalScorer")
            .field("model_revision", &self.model_revision)
            .field("vocabulary", &self.model.vocabulary_len())
            .finish()
    }
}

#[cfg(test)]
#[path = "bidirectional_tests.rs"]
mod tests;
