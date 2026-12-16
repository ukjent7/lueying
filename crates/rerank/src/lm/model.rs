//! 整句模型:权重加载、几何校验、编码与评分入口。
//!
//! 逐层前向与批式评分在 [`crate::lm::forward`],数值内核在 [`crate::lm::math`];
//! 这里只负责把权重文件变成模型,再把模型用到候选上。

use std::collections::{BTreeMap, HashMap};

use crate::lm::ModelError;
use crate::lm::forward::{BatchContext, BatchRow, HiddenState, Prefix};
use crate::lm::math::{LinearScratch, Matrix, dequant4_row, dot, dot_i8};
use crate::lm::weights::{PACKED_FORMAT, Pack, Tensor, Weights};
#[cfg(test)]
use crate::lm::{
    FORWARD_POSITIONS, LAST_ENCODED_LENGTH, LAST_ENCODED_POINTER, VOCABULARY_PROJECTIONS,
};
const UNK: u32 = 1;
pub(crate) const BOS: u32 = 2;

#[derive(Debug, Clone, Copy, serde::Deserialize, serde::Serialize)]
pub(crate) struct Config {
    pub(crate) vocab: usize,
    pub(crate) n_layer: usize,
    pub(crate) n_head: usize,
    #[serde(alias = "d_model")]
    pub(crate) n_embd: usize,
    pub(crate) context: usize,
}

pub(crate) struct Block {
    pub(crate) ln1_weight: Vec<f32>,
    pub(crate) ln1_bias: Vec<f32>,
    pub(crate) qkv_weight: Matrix,
    pub(crate) qkv_bias: Vec<f32>,
    pub(crate) proj_weight: Matrix,
    pub(crate) proj_bias: Vec<f32>,
    pub(crate) ln2_weight: Vec<f32>,
    pub(crate) ln2_bias: Vec<f32>,
    pub(crate) fc_weight: Matrix,
    pub(crate) fc_bias: Vec<f32>,
    pub(crate) out_weight: Matrix,
    pub(crate) out_bias: Vec<f32>,
}

#[derive(Default)]
pub(crate) struct FeedForwardScratch {
    pub(crate) normalized: Vec<f32>,
    pub(crate) hidden: Vec<f32>,
    pub(crate) kernel: LinearScratch,
}

#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct Variant {
    /// 训练时使用的上文窗口;0 表示与 `Config::context` 相同。
    pub(crate) window: usize,
    /// 上游 8M 按键模型用 tanh 近似的 GELU,整句模型用精确 erf。
    pub(crate) gelu_tanh: bool,
    /// 8M 按键模型自归一化,候选分数只算一次点积。
    pub(crate) self_normalized: bool,
}

pub struct SentenceModel {
    pub(crate) config: Config,
    pub(crate) index: HashMap<char, u32>,
    pub(crate) token: Matrix,
    pub(crate) position: Vec<f32>,
    pub(crate) blocks: Vec<Block>,
    pub(crate) final_weight: Vec<f32>,
    pub(crate) final_bias: Vec<f32>,
    /// 按键模型在每段嵌入上加的段落向量;整句模型为 `None`。
    pub(crate) segment: Option<Vec<f32>>,
    pub(crate) variant: Variant,
    pub(crate) attribution: String,
    pub(crate) license: String,
}

impl std::fmt::Debug for SentenceModel {
    /// The shape and provenance, never the weights: they run to tens of millions of values and
    /// nothing useful is learned from seeing them.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("SentenceModel")
            .field("vocab", &self.config.vocab)
            .field("n_layer", &self.config.n_layer)
            .field("n_head", &self.config.n_head)
            .field("n_embd", &self.config.n_embd)
            .field("context", &self.config.context)
            .field("attribution", &self.attribution)
            .finish()
    }
}

impl SentenceModel {
    pub fn load(bytes: &[u8]) -> Result<Self, ModelError> {
        Self::load_weights(Weights::parse(bytes)?)
    }

    pub(crate) fn load_weights(mut weights: Weights) -> Result<Self, ModelError> {
        #[derive(serde::Deserialize)]
        struct VariantConfig {
            context_chars: Option<usize>,
            #[serde(default)]
            gelu_tanh: bool,
            #[serde(default)]
            self_normalized: bool,
        }
        let config_json = weights.metadata("config")?;
        let config: Config = serde_json::from_str(config_json)
            .map_err(|error| ModelError::Header(error.to_string()))?;
        let variant: VariantConfig = serde_json::from_str(config_json)
            .map_err(|error| ModelError::Header(error.to_string()))?;
        let vocabulary: Vec<String> = serde_json::from_str(weights.metadata("vocab")?)
            .map_err(|error| ModelError::Header(error.to_string()))?;
        let attribution = weights
            .metadata("attribution")
            .unwrap_or_default()
            .to_owned();
        let license = weights.metadata("license").unwrap_or_default().to_owned();

        // Every dimension below is multiplied out while checking the tensors, and all of them come
        // from the file. Bounding them here means the later arithmetic cannot overflow, which is
        // simpler to be sure of than checking each multiplication.
        const LARGEST: usize = 1 << 20;
        if config.vocab > LARGEST
            || config.n_layer > LARGEST
            || config.n_embd > LARGEST
            || config.context > LARGEST
        {
            return Err(ModelError::Geometry(
                "a dimension is larger than any real model".into(),
            ));
        }
        if config.n_head == 0 || config.n_embd == 0 || !config.n_embd.is_multiple_of(config.n_head)
        {
            return Err(ModelError::Geometry(format!(
                "{} channels do not divide into {} heads",
                config.n_embd, config.n_head
            )));
        }
        if vocabulary.len() != config.vocab {
            return Err(ModelError::Geometry(format!(
                "vocabulary holds {} tokens but the configuration says {}",
                vocabulary.len(),
                config.vocab
            )));
        }

        let index = vocabulary
            .iter()
            .enumerate()
            .filter_map(|(id, token)| {
                let mut chars = token.chars();
                match (chars.next(), chars.next()) {
                    // Reserved tokens are spelled `<pad>` and are addressed by constant, not by text.
                    (Some(ch), None) => Some((ch, id as u32)),
                    _ => None,
                }
            })
            .collect();

        let mut blocks = Vec::with_capacity(config.n_layer);
        for layer in 0..config.n_layer {
            let name = |suffix: &str| format!("blocks.{layer}.{suffix}");
            blocks.push(Block {
                ln1_weight: weights.take(&name("ln1.weight"))?,
                ln1_bias: weights.take(&name("ln1.bias"))?,
                qkv_weight: weights.take_matrix(&name("qkv.weight"))?,
                qkv_bias: weights.take(&name("qkv.bias"))?,
                proj_weight: weights.take_matrix(&name("proj.weight"))?,
                proj_bias: weights.take(&name("proj.bias"))?,
                ln2_weight: weights.take(&name("ln2.weight"))?,
                ln2_bias: weights.take(&name("ln2.bias"))?,
                fc_weight: weights.take_matrix(&name("fc.weight"))?,
                fc_bias: weights.take(&name("fc.bias"))?,
                out_weight: weights.take_matrix(&name("out.weight"))?,
                out_bias: weights.take(&name("out.bias"))?,
            });
        }

        let model = Self {
            config,
            index,
            token: weights.take_matrix("tok.weight")?,
            position: weights.take("pos.weight")?,
            blocks,
            final_weight: weights.take("ln_f.weight")?,
            final_bias: weights.take("ln_f.bias")?,
            segment: weights.take_optional("segment.weight")?,
            variant: Variant {
                window: variant.context_chars.unwrap_or(0),
                gelu_tanh: variant.gelu_tanh,
                self_normalized: variant.self_normalized,
            },
            attribution,
            license,
        };
        model.check_geometry()?;
        Ok(model)
    }

    pub(crate) fn pack(
        &self,
        vocab: &[String],
        out: &mut impl std::io::Write,
    ) -> std::io::Result<()> {
        let width = self.config.n_embd;
        let mut pack = Pack::default();
        pack.matrix("tok.weight", [self.config.vocab, width], &self.token.inner);
        pack.float("pos.weight", &[self.config.context, width], &self.position);
        if let Some(segment) = &self.segment {
            // Folding this into positions would change the order of f32 additions.
            pack.float("segment.weight", &[width], segment);
        }
        pack.float("ln_f.weight", &[width], &self.final_weight);
        pack.float("ln_f.bias", &[width], &self.final_bias);
        for (layer, block) in self.blocks.iter().enumerate() {
            let name = |suffix| format!("blocks.{layer}.{suffix}");
            for (suffix, values) in [
                ("ln1.weight", &block.ln1_weight),
                ("ln1.bias", &block.ln1_bias),
                ("ln2.weight", &block.ln2_weight),
                ("ln2.bias", &block.ln2_bias),
                ("qkv.bias", &block.qkv_bias),
                ("proj.bias", &block.proj_bias),
                ("fc.bias", &block.fc_bias),
                ("out.bias", &block.out_bias),
            ] {
                pack.float(&name(suffix), &[values.len()], values);
            }
            for (suffix, shape, matrix) in [
                ("qkv.weight", [3 * width, width], &block.qkv_weight),
                ("proj.weight", [width, width], &block.proj_weight),
                ("fc.weight", [4 * width, width], &block.fc_weight),
                ("out.weight", [width, 4 * width], &block.out_weight),
            ] {
                pack.matrix(&name(suffix), shape, &matrix.inner);
            }
        }
        let mut config = serde_json::to_value(self.config)?;
        config["context_chars"] = serde_json::json!(self.variant.window);
        config["gelu_tanh"] = serde_json::json!(self.variant.gelu_tanh);
        config["self_normalized"] = serde_json::json!(self.variant.self_normalized);
        pack.write(
            out,
            BTreeMap::from([
                ("format", PACKED_FORMAT.into()),
                ("config", config.to_string()),
                ("vocab", serde_json::to_string(vocab)?),
                ("attribution", self.attribution.clone()),
                ("license", self.license.clone()),
            ]),
        )
    }

    pub(crate) fn check_geometry(&self) -> Result<(), ModelError> {
        let Config {
            vocab,
            n_embd,
            context,
            ..
        } = self.config;
        if context == 0 || vocab == 0 || self.variant.window > context {
            return Err(ModelError::Geometry(
                "invalid vocabulary or context window".into(),
            ));
        }
        // One table for every parameter vector, so a new tensor cannot be added to the struct and
        // silently skipped here.
        let mut vectors: Vec<(String, usize, usize)> = vec![
            ("pos.weight".into(), self.position.len(), context * n_embd),
            ("ln_f.weight".into(), self.final_weight.len(), n_embd),
            ("ln_f.bias".into(), self.final_bias.len(), n_embd),
        ];
        if let Some(segment) = &self.segment {
            vectors.push(("segment.weight".into(), segment.len(), n_embd));
        }
        let mut matrices: Vec<(String, &Matrix, usize, usize)> =
            vec![("tok.weight".into(), &self.token, vocab, n_embd)];
        for (layer, block) in self.blocks.iter().enumerate() {
            let name = |suffix: &str| format!("blocks.{layer}.{suffix}");
            vectors.extend([
                (name("ln1.weight"), block.ln1_weight.len(), n_embd),
                (name("ln1.bias"), block.ln1_bias.len(), n_embd),
                (name("ln2.weight"), block.ln2_weight.len(), n_embd),
                (name("ln2.bias"), block.ln2_bias.len(), n_embd),
                (name("qkv.bias"), block.qkv_bias.len(), 3 * n_embd),
                (name("proj.bias"), block.proj_bias.len(), n_embd),
                (name("fc.bias"), block.fc_bias.len(), 4 * n_embd),
                (name("out.bias"), block.out_bias.len(), n_embd),
            ]);
            matrices.extend([
                (name("qkv.weight"), &block.qkv_weight, 3 * n_embd, n_embd),
                (name("proj.weight"), &block.proj_weight, n_embd, n_embd),
                (name("fc.weight"), &block.fc_weight, 4 * n_embd, n_embd),
                (name("out.weight"), &block.out_weight, n_embd, 4 * n_embd),
            ]);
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
            if let Tensor::Quantized { scales, .. } = &matrix.inner
                && scales.len() != rows
            {
                return Err(ModelError::Geometry(format!(
                    "{name}.scale holds {} values, wanted {rows}",
                    scales.len()
                )));
            }
        }
        Ok(())
    }

    /// The corpus attribution carried in the weights file. Both corpora require it to travel with a
    /// model trained on them, which is why it lives in the file rather than beside it.
    pub fn attribution(&self) -> &str {
        &self.attribution
    }

    /// The licence of the **weights**, as an SPDX identifier, which is not the licence of the code
    /// that produced them. Empty when the file does not say — older files do not, and a caller that
    /// needs to know should treat silence as unknown rather than as permission.
    pub fn license(&self) -> &str {
        &self.license
    }

    pub fn context_length(&self) -> usize {
        self.window()
    }

    fn window(&self) -> usize {
        if self.variant.window == 0 {
            self.config.context
        } else {
            self.variant.window
        }
    }

    pub(crate) fn encode(&self, text: &str) -> Vec<u32> {
        self.encode_limited(text, usize::MAX)
    }

    /// 模型不会评分窗口之后的 token，编码和保留容量都限制在这个窗口内。
    pub(crate) fn encode_limited(&self, text: &str, limit: usize) -> Vec<u32> {
        let tokens: Vec<u32> = text
            .chars()
            .take(limit)
            .map(|ch| self.index.get(&ch).copied().unwrap_or(UNK))
            .collect();
        #[cfg(test)]
        LAST_ENCODED_POINTER.with(|pointer| pointer.set(tokens.as_ptr() as usize));
        #[cfg(test)]
        LAST_ENCODED_LENGTH.with(|length| length.set(tokens.len()));
        tokens
    }

    /// Mean log-probability per character of each candidate, conditioned on the committed text.
    ///
    /// The mean rather than the sum, because candidates of different lengths are otherwise not
    /// comparable. Callers are expected to pass only candidates that cover the whole key, which
    /// makes the lengths equal in practice; normalizing anyway means a caller that gets that wrong
    /// gets a degraded ranking rather than a meaningless one.
    pub fn score(&self, context: &str, candidates: &[&str]) -> Vec<f32> {
        if candidates.is_empty() {
            return Vec::new();
        }
        let longest = candidates
            .iter()
            .map(|text| text.chars().count())
            .max()
            .unwrap_or(0);
        let prefix = self.run_prefix(&self.prefix_tokens(context, longest));
        self.score_from_prefix(&prefix, candidates, None)
    }

    /// Score candidates with an optional shared token inserted after the cached prefix.
    pub(crate) fn score_from_prefix(
        &self,
        prefix: &Prefix<'_>,
        candidates: &[&str],
        boundary: Option<u32>,
    ) -> Vec<f32> {
        let offset = usize::from(boundary.is_some());
        let limit = self
            .config
            .context
            .saturating_sub(prefix.length + offset)
            .max(1);
        let tails: Vec<Vec<u32>> = candidates
            .iter()
            .map(|text| self.encode_limited(text, limit))
            .collect();

        // Candidates of one decision usually share their first characters, and a position's state
        // depends only on the tokens up to it, so each distinct prefix of a candidate is run once.
        // `steps[c][i]` is the batch row whose state predicts token `i + 1` of candidate `c`. The
        // last token of a candidate predicts nothing and is never run.
        let mut rows: Vec<BatchRow> = Vec::new();
        let opening = boundary.map(|token| {
            rows.push(BatchRow {
                token,
                parent: None,
                depth: 0,
                context: 0,
            });
            0
        });
        let mut known: HashMap<(usize, u32), usize> = HashMap::new();
        let steps: Vec<Vec<usize>> = tails
            .iter()
            .map(|tail| {
                let mut parent = opening;
                let mut path = Vec::with_capacity(tail.len().saturating_sub(1));
                for (depth, &token) in tail.iter().enumerate().take(tail.len().saturating_sub(1)) {
                    let key = (parent.map_or(0, |row| row + 1), token);
                    let row = *known.entry(key).or_insert_with(|| {
                        rows.push(BatchRow {
                            token,
                            parent,
                            depth: depth + offset,
                            context: 0,
                        });
                        rows.len() - 1
                    });
                    path.push(row);
                    parent = Some(row);
                }
                path
            })
            .collect();
        let hidden = self
            .run_batch(prefix, &[BatchContext::default()], &rows)
            .hidden;
        let mut normalizers = Vec::with_capacity(rows.len());
        self.log_normalizers_into(&hidden, &mut normalizers);

        let n_embd = self.config.n_embd;
        tails
            .iter()
            .zip(&steps)
            .map(|(tail, path)| {
                let Some(&first) = tail.first() else {
                    return f32::NEG_INFINITY;
                };
                // The same additions in the same order as `run_tail`, so the sum is the same f32.
                let mut running = if let Some(row) = opening {
                    self.token.dot_row(
                        &hidden[row * n_embd..(row + 1) * n_embd],
                        (first as usize).min(self.config.vocab - 1),
                        n_embd,
                    ) - normalizers[row]
                } else {
                    self.log_probability(&prefix.last_hidden, first)
                };
                for (&row, &next) in path.iter().zip(&tail[1..]) {
                    let next = (next as usize).min(self.config.vocab - 1);
                    running +=
                        self.token
                            .dot_row(&hidden[row * n_embd..(row + 1) * n_embd], next, n_embd)
                            - normalizers[row];
                }
                running / tail.len() as f32
            })
            .collect()
    }

    /// The committed text as tokens, opened with `BOS` and trimmed to leave room for the longest
    /// candidate.
    ///
    /// The position table is the hard limit on sequence length, so the context yields rather than
    /// the candidate: a truncated candidate would be scored on text the user did not type, whereas
    /// a truncated context only weakens the conditioning.
    pub(crate) fn prefix_tokens(&self, context: &str, longest: usize) -> Vec<u32> {
        // 整句模型把候选也算进 context 总长;按键模型的 context_chars 只限制上文,
        // 候选长度由位置表 capacity 另行限制,与上游 `write_golden` 的切法一致。
        let room = if self.variant.window == 0 {
            self.config.context.saturating_sub(longest + 1)
        } else {
            self.variant.window
        };
        // 词表外的字符(常见的是上一句结尾的标点)对条件没有信息量,只会把
        // 上文结尾变成 <unk>;剥掉它们,上游横评里 25M 的整句有上文 top-1
        // 从 87.0% 抬到 89.9%(metasequoiaime/chinese-ime-lm #91,sentences-ctx-v1)。
        let encoded: Vec<u32> = self
            .encode(context)
            .into_iter()
            .filter(|&token| token != UNK)
            .collect();
        let start = encoded.len().saturating_sub(room);
        let mut tokens = Vec::with_capacity(encoded.len() - start + 1);
        tokens.push(BOS);
        tokens.extend_from_slice(&encoded[start..]);
        tokens
    }

    /// Scores each candidate on its own against the prefix: what `score` did before it ran shared
    /// prefixes once, kept so the tests can hold the batched path to the same bits.
    #[cfg(test)]
    pub(crate) fn score_against(&self, prefix: &Prefix<'_>, candidates: &[&str]) -> Vec<f32> {
        candidates
            .iter()
            .map(|text| {
                let tail = self.encode(text);
                if tail.is_empty() {
                    return f32::NEG_INFINITY;
                }
                let limit = self.config.context.saturating_sub(prefix.length).max(1);
                let tail = &tail[..tail.len().min(limit)];
                self.score_tail(prefix, tail) / tail.len() as f32
            })
            .collect()
    }

    pub(crate) fn embed(&self, tokens: &[u32], offset: usize) -> Vec<f32> {
        #[cfg(test)]
        FORWARD_POSITIONS.with(|count| count.set(count.get() + tokens.len()));
        let n_embd = self.config.n_embd;
        let mut x = vec![0.0; tokens.len() * n_embd];
        for (step, &token) in tokens.iter().enumerate() {
            let token = (token as usize).min(self.config.vocab - 1);
            let position = (offset + step).min(self.config.context - 1);
            let row = &mut x[step * n_embd..(step + 1) * n_embd];
            let position_row = &self.position[position * n_embd..(position + 1) * n_embd];
            self.token.embed_row(token, position_row, row);
            if let Some(segment) = &self.segment {
                for (slot, &value) in row.iter_mut().zip(segment) {
                    *slot += value;
                }
            }
        }
        x
    }

    /// 同一隐藏状态的完整词表只投影一次，后续 token 只计算自己的 logit。
    pub(crate) fn log_probability(&self, hidden: &HiddenState, token: u32) -> f32 {
        let token = (token as usize).min(self.config.vocab - 1);
        if self.variant.self_normalized {
            return self
                .token
                .dot_row(&hidden.values, token, self.config.n_embd);
        }
        let offset = hidden
            .log_normalizer
            .get_or_init(|| self.project(&hidden.values).1);
        self.token
            .dot_row(&hidden.values, token, self.config.n_embd)
            - offset
    }

    /// 全词表 logits 与归一化常数保持既有的点积、最高值和指数求和顺序。
    pub(crate) fn project(&self, hidden: &[f32]) -> (Vec<f32>, f32) {
        #[cfg(test)]
        VOCABULARY_PROJECTIONS.with(|count| count.set(count.get() + 1));
        let n_embd = self.config.n_embd;
        let mut logits = Vec::with_capacity(self.config.vocab);
        let mut highest = f32::NEG_INFINITY;
        match &self.token.inner {
            Tensor::Float(values) => {
                for row in values.chunks_exact(n_embd).take(self.config.vocab) {
                    let logit = dot(hidden, row);
                    highest = highest.max(logit);
                    logits.push(logit);
                }
            }
            Tensor::Quantized { values, scales } => {
                for (row, &scale) in values
                    .chunks_exact(n_embd)
                    .zip(&scales[..self.config.vocab])
                    .take(self.config.vocab)
                {
                    let logit = dot_i8(hidden, row) * scale;
                    highest = highest.max(logit);
                    logits.push(logit);
                }
            }
            Tensor::Quantized4 {
                values,
                scales,
                zeros,
                group_size,
            } => {
                let mut decoded = Vec::new();
                for index in 0..self.config.vocab {
                    dequant4_row(
                        values,
                        scales,
                        zeros.as_deref(),
                        index,
                        n_embd,
                        *group_size,
                        &mut decoded,
                    );
                    let logit = dot(hidden, &decoded);
                    highest = highest.max(logit);
                    logits.push(logit);
                }
            }
        }
        let sum: f32 = logits.iter().map(|logit| (logit - highest).exp()).sum();
        let offset = highest + sum.ln();
        (logits, offset)
    }

    /// 返回每个 token 的对数概率，公开的完整分布入口仍计算所有行。
    #[cfg(test)]
    pub(crate) fn distribution(&self, hidden: &[f32]) -> Vec<f32> {
        let (mut logits, offset) = self.project(hidden);
        for logit in &mut logits {
            *logit -= offset;
        }
        logits
    }

    /// The identifier this model uses for `character`, when it has one.
    pub fn token(&self, character: char) -> Option<u32> {
        self.index.get(&character).copied()
    }
}

/// `bench-api`:自包含评测用的确定性微型字符模型。
///
/// 与测试夹具同一套算术权重,但字符索引由调用方给定,因此 Bench 可以在**零外部
/// 大文件**的条件下跑真实 [`crate::NeuralScorer`] 路径。没有随机数、时钟或文件
/// 系统参与:两个进程得到逐位相同的权重与分数。只用于对照评测,不进入生产装配。
#[cfg(any(test, feature = "bench-api"))]
impl SentenceModel {
    pub fn deterministic(chars: impl IntoIterator<Item = char>) -> Self {
        let mut chars: Vec<char> = chars.into_iter().collect();
        chars.sort_unstable();
        chars.dedup();
        let width = 8;
        let context = 8;
        let layers = 1;
        let vocab = chars.len() + 3;
        let matrix = |rows: usize, cols: usize, salt: usize| Matrix {
            inner: Tensor::Float(
                (0..rows * cols)
                    .map(|i| (((i * 7 + salt) % 23) as f32 - 11.0) / 64.0)
                    .collect(),
            ),
        };
        let vector = |count: usize, salt: usize| -> Vec<f32> {
            (0..count)
                .map(|i| (((i * 3 + salt) % 19) as f32 - 9.0) / 32.0)
                .collect()
        };
        Self {
            config: Config {
                vocab,
                n_layer: layers,
                n_head: 2,
                n_embd: width,
                context,
            },
            index: chars
                .iter()
                .enumerate()
                .map(|(index, &character)| (character, index as u32 + 3))
                .collect(),
            token: matrix(vocab, width, 1),
            position: vector(context * width, 2),
            blocks: (0..layers)
                .map(|layer| Block {
                    ln1_weight: vector(width, layer + 1),
                    ln1_bias: vector(width, layer + 2),
                    qkv_weight: matrix(3 * width, width, layer + 3),
                    qkv_bias: vector(3 * width, layer + 4),
                    proj_weight: matrix(width, width, layer + 5),
                    proj_bias: vector(width, layer + 6),
                    ln2_weight: vector(width, layer + 7),
                    ln2_bias: vector(width, layer + 8),
                    fc_weight: matrix(4 * width, width, layer + 9),
                    fc_bias: vector(4 * width, layer + 10),
                    out_weight: matrix(width, 4 * width, layer + 11),
                    out_bias: vector(width, layer + 12),
                })
                .collect(),
            final_weight: vector(width, 13),
            final_bias: vector(width, 14),
            segment: None,
            variant: Variant::default(),
            attribution: "lueying-bench edit-eval synthetic fixture".to_owned(),
            license: "synthetic".to_owned(),
        }
    }
}
