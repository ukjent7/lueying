//! Deterministic synthetic models shared by the inference and rerank tests.
//!
//! Every builder here is arithmetic rather than random unless a test says otherwise, so a failure
//! is reproducible and the values are the same on every target.

use std::collections::HashMap;
use std::sync::Arc;

use super::*;

pub(crate) const ALPHABET: [char; 12] = [
    '你', '好', '我', '很', '吗', '他', '们', '在', '开', '会', '是', '的',
];

/// Every character the small indexed model knows; all are inside [`ALPHABET`].
const INDEXED: [char; 5] = ['你', '好', '吗', '我', '很'];

/// The shape of a synthetic model. Weights come from the shared generators below.
pub(crate) struct Spec {
    pub(crate) width: usize,
    pub(crate) heads: usize,
    pub(crate) layers: usize,
    pub(crate) vocab: usize,
    pub(crate) context: usize,
    pub(crate) quantized: bool,
    pub(crate) indexed: bool,
}

impl Spec {
    /// The model the inference parity tests use: eight tokens, no character index.
    pub(crate) fn simple(width: usize, heads: usize, layers: usize, quantized: bool) -> Self {
        Self {
            width,
            heads,
            layers,
            vocab: 8,
            context: 64,
            quantized,
            indexed: false,
        }
    }

    /// A small indexed model, so rerank decisions can look up every character they score.
    pub(crate) fn indexed(width: usize, heads: usize, layers: usize, context: usize) -> Self {
        Self {
            width,
            heads,
            layers,
            vocab: 8,
            context,
            quantized: false,
            indexed: true,
        }
    }
}

pub(crate) fn matrix(rows: usize, cols: usize, quantized: bool, salt: usize) -> Matrix {
    Matrix {
        inner: if quantized {
            Tensor::Quantized {
                values: (0..rows * cols)
                    .map(|i| ((i * 7 + salt) % 23) as i8 - 11)
                    .collect::<Vec<_>>()
                    .into(),
                scales: (0..rows).map(|i| (i % 7 + 1) as f32 / 128.0).collect(),
            }
        } else {
            Tensor::Float(
                (0..rows * cols)
                    .map(|i| (((i * 7 + salt) % 23) as f32 - 11.0) / 64.0)
                    .collect(),
            )
        },
    }
}

pub(crate) fn vector(count: usize, salt: usize) -> Vec<f32> {
    (0..count)
        .map(|i| (((i * 3 + salt) % 19) as f32 - 9.0) / 32.0)
        .collect()
}

pub(crate) fn input(width: usize, rows: usize) -> Vec<f32> {
    (0..width * rows)
        .map(|i| {
            if i % 11 == 0 {
                -0.0
            } else {
                ((i * 11 % 31) as f32 - 15.0) / 16.0
            }
        })
        .collect()
}

pub(crate) fn bits(values: &[f32]) -> Vec<u32> {
    values.iter().map(|value| value.to_bits()).collect()
}

pub(crate) fn model(spec: &Spec) -> SentenceModel {
    let Spec {
        width,
        heads,
        layers,
        vocab,
        context,
        quantized,
        indexed,
    } = *spec;
    SentenceModel {
        config: Config {
            vocab,
            n_layer: layers,
            n_head: heads,
            n_embd: width,
            context,
        },
        index: if indexed {
            INDEXED
                .iter()
                .enumerate()
                .map(|(index, &character)| (character, index as u32 + 3))
                .collect()
        } else {
            HashMap::new()
        },
        token: matrix(vocab, width, quantized, 1),
        position: vector(context * width, 2),
        blocks: (0..layers)
            .map(|layer| Block {
                ln1_weight: vector(width, layer + 1),
                ln1_bias: vector(width, layer + 2),
                qkv_weight: matrix(3 * width, width, quantized, layer + 3),
                qkv_bias: vector(3 * width, layer + 4),
                proj_weight: matrix(width, width, quantized, layer + 5),
                proj_bias: vector(width, layer + 6),
                ln2_weight: vector(width, layer + 7),
                ln2_bias: vector(width, layer + 8),
                fc_weight: matrix(4 * width, width, quantized, layer + 9),
                fc_bias: vector(4 * width, layer + 10),
                out_weight: matrix(width, 4 * width, quantized, layer + 11),
                out_bias: vector(width, layer + 12),
            })
            .collect(),
        final_weight: vector(width, 13),
        final_bias: vector(width, 14),
        segment: None,
        variant: Default::default(),
        attribution: String::new(),
        license: String::new(),
    }
}

/// The one-layer model most rerank tests use: a real character index, but small enough to score a
/// batch of candidates in a few microseconds.
pub(crate) fn rerank_model() -> Arc<SentenceModel> {
    Arc::new(model(&Spec::indexed(8, 2, 1, 8)))
}

pub(crate) fn topic_model() -> Arc<SentenceModel> {
    let width = 256;
    let mut model = model(&Spec::indexed(width, 4, 1, 8));
    let mut stream = Stream(0x28db_49d7);
    let mut embeddings = (0..8 * width).map(|_| stream.unit()).collect::<Vec<_>>();
    for (reference, related) in [(3, 4), (5, 6)] {
        for i in 0..width {
            embeddings[related * width + i] =
                embeddings[reference * width + i] + 0.1 * embeddings[related * width + i];
        }
    }
    model.token.inner = Tensor::Float(embeddings);
    model.position.fill(0.0);
    model.final_weight.fill(1.0);
    model.final_bias.fill(0.0);
    Arc::new(model)
}

/// A small deterministic stream, so fixtures are not built from arithmetic progressions whose
/// regularity could hide an indexing mistake.
pub(crate) struct Stream(pub(crate) u64);

impl Stream {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(crate) fn unit(&mut self) -> f32 {
        (self.next() % 2001) as f32 / 1000.0 - 1.0
    }

    pub(crate) fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound as u64) as usize
    }
}

pub(crate) fn random_matrix(
    stream: &mut Stream,
    rows: usize,
    inputs: usize,
    quantized: bool,
) -> Matrix {
    Matrix {
        inner: if quantized {
            Tensor::Quantized {
                values: (0..rows * inputs)
                    .map(|_| (stream.next() % 255) as u8 as i8)
                    .collect::<Vec<_>>()
                    .into(),
                scales: (0..rows)
                    .map(|_| (stream.below(15) + 1) as f32 / 512.0)
                    .collect(),
            }
        } else {
            Tensor::Float((0..rows * inputs).map(|_| stream.unit() / 4.0).collect())
        },
    }
}

/// A model with every dimension chosen to miss the kernel's block sizes: the width is not a
/// multiple of eight, and the vocabulary is not a multiple of anything.
pub(crate) fn random_model(
    width: usize,
    heads: usize,
    layers: usize,
    quantized: bool,
) -> Arc<SentenceModel> {
    let mut stream = Stream::new(0x9e37_79b9_7f4a_7c15 ^ (width * 31 + layers) as u64);
    let vocab = 3 + ALPHABET.len() + 2;
    let context = 24;
    let vector = |count: usize, stream: &mut Stream| -> Vec<f32> {
        (0..count).map(|_| stream.unit() / 2.0).collect()
    };
    let blocks = (0..layers)
        .map(|_| Block {
            ln1_weight: vector(width, &mut stream).iter().map(|v| 1.0 + v).collect(),
            ln1_bias: vector(width, &mut stream),
            qkv_weight: random_matrix(&mut stream, 3 * width, width, quantized),
            qkv_bias: vector(3 * width, &mut stream),
            proj_weight: random_matrix(&mut stream, width, width, quantized),
            proj_bias: vector(width, &mut stream),
            ln2_weight: vector(width, &mut stream).iter().map(|v| 1.0 + v).collect(),
            ln2_bias: vector(width, &mut stream),
            fc_weight: random_matrix(&mut stream, 4 * width, width, quantized),
            fc_bias: vector(4 * width, &mut stream),
            out_weight: random_matrix(&mut stream, width, 4 * width, quantized),
            out_bias: vector(width, &mut stream),
        })
        .collect();
    Arc::new(SentenceModel {
        config: Config {
            vocab,
            n_layer: layers,
            n_head: heads,
            n_embd: width,
            context,
        },
        index: ALPHABET
            .iter()
            .enumerate()
            .map(|(index, &character)| (character, index as u32 + 3))
            .collect(),
        token: random_matrix(&mut stream, vocab, width, quantized),
        position: vector(context * width, &mut stream),
        blocks,
        final_weight: vector(width, &mut stream).iter().map(|v| 1.0 + v).collect(),
        final_bias: vector(width, &mut stream),
        segment: None,
        variant: Default::default(),
        attribution: String::new(),
        license: String::new(),
    })
}
