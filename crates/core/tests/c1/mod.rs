//! Synthetic in-memory C1 assets. Only the reader's fixed compatibility inputs
//! (schemas, layouts, punctuation and reading-source checksum) come from disk.
use ed25519_dalek::{Signer, SigningKey};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const LAYOUTS: &[u8] = include_bytes!("../../../../extensions/shuangpin/layouts.json");
const PUNCT: &[u8] = include_bytes!("../../../../dict/v1/punctuation.txt");
const SPECIALS: &[u8] = &[0, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0];
const ID: [u8; 32] = [0x17; 32];
const FEATURE: &[u8] = b"v1_shared_brain_feat_schema_16d_r6_ctx96";
const A: u32 = '啊' as u32;

pub type Parts = BTreeMap<u32, Vec<u8>>;
pub struct Fixture {
    pub base: Vec<u8>,
    pub language: Vec<u8>,
    pub manifest: Value,
}

pub fn sign(m: &Value) -> (Vec<u8>, [u8; 64], [u8; 32]) {
    let raw = serde_json::to_vec(m).unwrap();
    let key = SigningKey::from_bytes(&[0xc1; 32]);
    let sig = key.sign(&raw).to_bytes();
    (raw, sig, key.verifying_key().to_bytes())
}

fn digest(b: &[u8]) -> String {
    format!("{:x}", Sha256::digest(b))
}
pub fn describe(b: &[u8]) -> Value {
    json!({"length":b.len(),"sha256":digest(b)})
}
fn words(v: &[u32]) -> Vec<u8> {
    v.iter().flat_map(|x| x.to_le_bytes()).collect()
}
fn put(b: &mut [u8], offset: usize, v: &[u8]) {
    b[offset..offset + v.len()].copy_from_slice(v)
}

fn container(base: bool, identity: &[u8], parts: Parts) -> Vec<u8> {
    let strides: BTreeMap<u32, u32> = include_str!("../../../../dict/v1/schema")
        .lines()
        .map(|s| {
            let mut fields = s.split_whitespace();
            (
                fields.next().unwrap().parse().unwrap(),
                fields.nth(1).unwrap().parse().unwrap(),
            )
        })
        .collect();
    let mut b = vec![0; 112 + 32 * parts.len()];
    put(&mut b, 0, if base { b"LYB1" } else { b"LYM1" });
    put(
        &mut b,
        4,
        &words(&[
            if base { 0x10001 } else { 1 },
            0x01020304,
            parts.len() as u32,
        ]),
    );
    put(&mut b, 24, identity);
    put(&mut b, 104, &512u32.to_le_bytes());
    for (i, (k, data)) in parts.into_iter().enumerate() {
        let offset = b.len().next_multiple_of(8);
        b.resize(offset, 0);
        let stride = strides.get(&k).copied().unwrap_or(0);
        let n = data.len() as u32;
        let d = 112 + i * 32;
        put(
            &mut b,
            d,
            &words(&[
                k,
                u32::from(strides.contains_key(&k)),
                offset as u32,
                0,
                n,
                0,
                n / stride.max(1),
                stride,
            ]),
        );
        b.extend(data);
    }
    let len = b.len() as u64;
    put(&mut b, 16, &len.to_le_bytes());
    b
}

fn table(neural: bool) -> Vec<u8> {
    let mut b = b"LYC1\x01\0\0\0".to_vec();
    b.extend(ID);
    let params: [f32; 4] = if neural {
        [1., 0., 0., 0.]
    } else {
        [1., 2048., 256., 16.]
    };
    b.extend(params.into_iter().flat_map(f32::to_le_bytes));
    b.extend(words(&[1, 0, 9900, 1000, 0, 0]));
    b
}
pub fn stat() -> Parts {
    Parts::from([(29, table(false))])
}

pub fn phrase() -> Parts {
    let mut parts = stat();
    // Unigram automaton with one root and a single self-transition.
    let mut p = b"PGR1\x01\0\x01\0".to_vec();
    p.extend(words(&[
        1,
        1,
        256,
        (-512i32) as u32,
        0,
        0,
        0,
        1,
        0,
        A,
        0,
        0,
    ]));
    parts.insert(32, p);
    parts
}

// Unit quantization scales and zero weights make all 36 edge and 12 quality
// golden outputs exactly zero, independent of the inference implementation.
fn network(vocab: &[u8]) -> Vec<u8> {
    let lines = include_str!("../../../../dict/v1/lyn1.schema").lines();
    let n = lines.clone().count();
    let mut b = vec![0; 128 + 72 * n];
    put(&mut b, 0, b"LYN1");
    put(&mut b, 4, &words(&[1, 0x01020304, n as u32]));
    put(&mut b, 24, &words(&[31, 6 | (256 << 16)]));
    put(&mut b, 32, &Sha256::digest(vocab));
    put(&mut b, 64, &Sha256::digest(FEATURE));
    put(&mut b, 96, &ID);
    for (i, line) in lines.enumerate() {
        let mut fields = line.split_whitespace();
        let name = fields.next().unwrap();
        let ty = fields.next().unwrap().parse::<u32>().unwrap();
        let dims: Vec<u32> = fields.map(|s| s.parse().unwrap()).collect();
        let size = dims.iter().product::<u32>() as usize
            * match ty {
                1 => 1,
                4 => 2,
                _ => 4,
            };
        let d = 128 + i * 72;
        let start = b.len();
        put(&mut b, d, name.as_bytes());
        put(&mut b, d + 32, &words(&[ty, dims.len() as u32]));
        put(&mut b, d + 40, &words(&dims));
        put(&mut b, d + 56, &(start as u64).to_le_bytes());
        put(&mut b, d + 64, &(size as u64).to_le_bytes());
        b.resize((start + size).next_multiple_of(8), 0);
        if name.ends_with(".s") {
            for x in b[start..start + size].as_chunks_mut::<4>().0.iter_mut() {
                x.copy_from_slice(&1f32.to_le_bytes())
            }
        } else if name == "probe.key_bytes" {
            for x in b[start..start + size].as_chunks_mut::<80>().0.iter_mut() {
                x[0] = b'a'
            }
        }
    }
    let len = b.len() as u64;
    put(&mut b, 16, &len.to_le_bytes());
    b
}

pub fn neural() -> Parts {
    let vocab: Vec<u8> = (0u16..6)
        .chain(0x4e00..0x4e00 + 8122)
        .flat_map(u16::to_le_bytes)
        .collect();
    let probes: Vec<_> = (0..4)
        .map(|i| {
            json!({"key_len":1,"ctx_len":0,"ctx_type":i,
        "cand_ids":[A-0x4e00+6],"cand_len":1,"span_ends":[1],"neg_cand_ids":[6,7,8,9,10,11,12,13],
        "target_pos_idx":0,"stat_features":vec![0;16]})
        })
        .collect();
    let mut probe = words(&[1, 1f32.to_bits(), 7, 7f32.to_bits()]);
    probe.extend(&ID[..4]);
    Parts::from([
        (28, probe),
        (29, table(true)),
        (30, network(&vocab)),
        (31, vocab),
        (32, serde_json::to_vec(&probes).unwrap()),
    ])
}

pub fn fixture(extra: Parts) -> Fixture {
    let scalar = words(&[A, A]);
    let mut tokens = scalar.clone();
    tokens.extend(SPECIALS);
    for (i, c) in serde_json::from_slice::<String>(PUNCT)
        .unwrap()
        .chars()
        .enumerate()
    {
        tokens.extend(words(&[c as u32, 0x4dc0 + i as u32]));
    }
    tokens.extend(words(&[u32::MAX, 0x4dff]));
    let mut identity = vec![0xc1; 16];
    identity.extend(Sha256::digest(&tokens));
    identity.extend(Sha256::digest(b"synthetic reading a"));
    let reading = words(&[A, 1 | (3 << 16)]);
    let base = container(
        true,
        &identity,
        Parts::from([
            (1, "啊".as_bytes().to_vec()),
            (2, words(&[0, 3])),
            (3, scalar),
            (4, b"a\0\0\0\0\0\0\0".to_vec()),
            (5, reading.clone()),
            (6, reading),
            (7, LAYOUTS.to_vec()),
            (8, vec![]),
            (9, vec![1]),
            (10, words(&[1, A, 0, 1])),
            (11, vec![]),
            (12, vec![]),
            (13, vec![]),
            (14, words(&[97 << 16, 1 | (1 << 16)])),
        ]),
    );
    let mut shards = 1u32.to_le_bytes().repeat(65537);
    shards[..4].fill(0);
    let mut uni = (-10240i16).to_le_bytes().repeat(65536);
    put(&mut uni, 2 * A as usize, &(-32i16).to_le_bytes());
    let mut lm = Parts::from([
        (21, shards),
        (22, words(&[0, 0, 0, 0, 0, 1])),
        (23, (A as u16).to_le_bytes().to_vec()),
        (24, vec![1]),
        (25, uni),
        (26, SPECIALS.to_vec()),
        (27, vec![]),
    ]);
    let mut components = json!({});
    for (k, v) in &extra {
        components[k.to_string()] = describe(v)
    }
    let neural = extra.contains_key(&30);
    let tokenizer = extra.get(&31).map(|v| digest(v));
    lm.extend(extra);
    let language = container(false, &identity, lm);
    let manifest = json!({
        "generation":"c1".repeat(16),"token":digest(&tokens),"reading":digest(b"synthetic reading a"),
        "compatibility":"v1-clean-bmp","minimum_reader":2,"units_per_nat":512,"state":"last4-le-zero-pad","isa":"scalar",
        "dependencies":{"language.lym":["base.lyb"]},"build":digest(b"C1 synthetic fixture"),
        "punctuation":digest(PUNCT),"layouts":digest(LAYOUTS),"syllables":digest(br#"{"a":1}"#),
        "reading_source":digest(include_bytes!("../../../dict/data/readings.tsv")),
        "experimental":false,"release_allowed":true,"retraining_required":false,
        "licenses":{"synthetic-test-only":{"distribution":true,"quarantine":false}},
        "files":{"base.lyb":describe(&base),"language.lym":describe(&language)},
        "components":components,"calibration_id":"17".repeat(32),
        "thresholds":if neural {"neural-lyc1"}else{"stat-ladder2048-lyc1"},
        "neural_tokenizer":tokenizer,"probes":if neural {vec![28,32]}else{vec![]},
        "feature_schema":if neural {digest(FEATURE)}else{digest(b"margin-ladder-2048-256x16-v3")}
    });
    Fixture {
        base,
        language,
        manifest,
    }
}
