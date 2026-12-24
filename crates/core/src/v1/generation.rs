//! V1 release boundary shared by the service and offline verifier.
use super::{
    brain_neural::{Bundle, NeuralBrain, Probe},
    brain_phrase::PhraseBrain,
    brain_stat::{Calibration, Proposer, StatBrain, paired},
    calibration::sha,
    channel::Lexicon,
    *,
};
use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::{Value, json};
use std::collections::BTreeMap;

pub enum LoadedBrain<'a> {
    Stat(Box<StatBrain<'a>>),
    Neural(Box<NeuralBrain<'a>>),
    Phrase(Box<PhraseBrain<'a>>),
}

// Only offline calibration tests consume a bare pair without a manifest.
#[cfg(test)]
pub(crate) fn load_generation<'a>(
    base: &'a [u8],
    language: &'a [u8],
    expected: [Digest; 2],
) -> Result<(Lexicon<'a>, LoadedBrain<'a>), &'static str> {
    if [sha(base), sha(language)] != expected
        || base.len() < 112
        || language.len() < 112
        || base[24..104] != language[24..104]
    {
        return Err("generation integrity");
    }
    let (lex, brain) = paired(base, language, [0; 32])?;
    Ok((lex, assemble(brain)?))
}

fn assemble<'a>(mut brain: StatBrain<'a>) -> Result<LoadedBrain<'a>, &'static str> {
    let [section28, table, model, vocab, inputs] =
        brain.lm.as_ref().ok_or("missing language")?.components();
    let calibration = table
        .get(8..40)
        .ok_or("missing calibration")?
        .try_into()
        .unwrap();
    let table_sha = sha(table);
    if model.is_empty() {
        if !section28.is_empty() || !vocab.is_empty() {
            return Err("partial neural generation");
        }
        brain.calibration = Calibration::parse(table, table_sha, calibration)?;
        if !brain.calibration.margin() || brain.calibration.validated.is_empty() {
            return Err("unknown statistical calibration");
        }
        if inputs.starts_with(b"PGR1") {
            let phrase = PhraseBrain::load(brain, inputs).map_err(|x| x.0)?;
            return Ok(LoadedBrain::Phrase(Box::new(phrase)));
        }
        if !inputs.is_empty() {
            return Err("partial neural generation");
        }
        return Ok(LoadedBrain::Stat(Box::new(brain)));
    }
    let probes: Vec<Probe> = serde_json::from_slice(inputs).map_err(|_| "invalid probe inputs")?;
    let bundle = Bundle {
        model,
        table,
        section28,
        vocab,
        probes: &probes,
        model_sha: sha(model),
        table_sha,
        probe_sha: sha(section28),
        calibration,
    };
    let net = NeuralBrain::load_bundle(brain, bundle).map_err(|x| x.0)?;
    Ok(LoadedBrain::Neural(Box::new(net)))
}

#[cfg(test)]
#[test]
fn reject_short_and_mixed() {
    for n in 0..113 {
        let b = vec![0; n];
        assert!(load_generation(&b, &b, [sha(&b); 2]).is_err());
    }
    let mut a = [0; 112];
    let b = a;
    a[40] = 1;
    assert!(matches!(
        load_generation(&a, &b, [sha(&a), sha(&b)]),
        Err("generation integrity")
    ));
}

pub struct Generation<'a> {
    pub lex: Lexicon<'a>,
    pub brain: LoadedBrain<'a>,
    pub digests: [Digest; 2],
}

pub fn public_key(s: &str) -> Result<Digest, &'static str> {
    if s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("expected 32-byte Ed25519 public key in hex");
    }
    let mut key = [0; 32];
    for (i, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&s[2 * i..2 * i + 2], 16).map_err(|_| "public key")?;
    }
    Ok(key)
}

pub fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

const PUNCTUATION: &[u8] = include_bytes!("../../../../dict/v1/punctuation.txt");

fn token_digest(index: &lueying_dict::v1::ReadingIndex) -> Digest {
    let mut bytes = index.token_table().to_vec();
    bytes.extend([0, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0]);
    let punctuation: String = serde_json::from_slice(PUNCTUATION).unwrap();
    for (i, c) in punctuation.chars().enumerate() {
        bytes.extend((c as u32).to_le_bytes());
        bytes.extend((0x4dc0 + i as u32).to_le_bytes());
    }
    bytes.extend(u32::MAX.to_le_bytes());
    bytes.extend(0x4dffu32.to_le_bytes());
    sha(&bytes)
}

// Reject duplicate keys even in nested file and component claims.
struct Unique(Value);

impl<'de> serde::Deserialize<'de> for Unique {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::{Error, MapAccess, SeqAccess, Visitor};
        struct Json;
        impl<'de> Visitor<'de> for Json {
            type Value = Unique;
            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("JSON with unique object keys")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Unique, A::Error> {
                let mut obj = serde_json::Map::new();
                while let Some((key, Unique(value))) = map.next_entry::<String, Unique>()? {
                    if obj.insert(key, value).is_some() {
                        return Err(A::Error::custom("duplicate field"));
                    }
                }
                Ok(Unique(Value::Object(obj)))
            }
            fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Unique, A::Error> {
                let mut array = Vec::new();
                while let Some(Unique(value)) = seq.next_element()? {
                    array.push(value);
                }
                Ok(Unique(Value::Array(array)))
            }
            fn visit_str<E>(self, s: &str) -> Result<Unique, E> {
                Ok(Unique(s.into()))
            }
            fn visit_bool<E>(self, b: bool) -> Result<Unique, E> {
                Ok(Unique(b.into()))
            }
            fn visit_unit<E>(self) -> Result<Unique, E> {
                Ok(Unique(Value::Null))
            }
            fn visit_u64<E>(self, n: u64) -> Result<Unique, E> {
                Ok(Unique(n.into()))
            }
            fn visit_i64<E>(self, n: i64) -> Result<Unique, E> {
                Ok(Unique(n.into()))
            }
            fn visit_f64<E>(self, n: f64) -> Result<Unique, E> {
                Ok(Unique(n.into()))
            }
        }
        d.deserialize_any(Json)
    }
}

/// Deployment mode is chosen before opening any asset, never from its metadata.
#[derive(Clone, Copy)]
pub enum Admission {
    Release(Digest),
    UnsignedCandidate,
}

impl Admission {
    pub fn configured(key: Option<&str>, allow_candidate: bool) -> Result<Self, &'static str> {
        match key {
            Some(key) => public_key(key).map(Self::Release),
            None if allow_candidate => Ok(Self::UnsignedCandidate),
            None => Err("V1 release requires a public key (LUEYING_V1_PUBLIC_KEY)"),
        }
    }
}

/// Opaque so callers cannot change any metadata between verification and use.
pub struct Manifest(Value);

impl Manifest {
    /// Formal releases always require an authenticated, explicitly releasable manifest.
    pub fn release(
        raw: &[u8],
        sig: &[u8],
        key: impl Into<Option<Digest>>,
    ) -> Result<Self, &'static str> {
        let key = key.into().ok_or("release requires a public key")?;
        let m = Self::parse(raw, sig, Some(key))?;
        if m["experimental"] != false || m["release_allowed"] != true {
            return Err("expected experimental=false and release_allowed=true");
        }
        if m["compatibility"] != "v1-clean-bmp" || m["retraining_required"] != false {
            return Err("unsupported release compatibility");
        }
        Ok(Self(m))
    }

    /// Directory-backed development assets must have no signature entry at all.
    pub fn unsigned_candidate(dir: &std::path::Path, raw: &[u8]) -> Result<Self, String> {
        match dir.join("manifest.sig").symlink_metadata() {
            Ok(_) => Err("manifest.sig present without a public key".into()),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                Self::candidate(raw, &[], None).map_err(String::from)
            }
            Err(e) => Err(format!("manifest.sig: {e}")),
        }
    }

    /// Explicit offline/test path. Never selected by manifest contents in production.
    pub fn candidate(
        raw: &[u8],
        sig: &[u8],
        key: impl Into<Option<Digest>>,
    ) -> Result<Self, &'static str> {
        let m = Self::parse(raw, sig, key.into())?;
        if m["experimental"] != true
            || m["release_allowed"] != false
            || m["retraining_required"] != (m["compatibility"] == "v1-qrich-bmp")
        {
            return Err("expected experimental candidate");
        }
        Ok(Self(m))
    }

    fn parse(raw: &[u8], sig: &[u8], key: Option<Digest>) -> Result<Value, &'static str> {
        if raw.len() > 65536 {
            return Err("manifest size");
        }
        if let Some(key) = key {
            VerifyingKey::from_bytes(&key)
                .and_then(|k| k.verify_strict(raw, &Signature::from_slice(sig)?))
                .map_err(|_| "invalid signature")?;
        } else if !sig.is_empty() {
            return Err("signature requires a public key");
        }
        let Unique(m) = serde_json::from_slice(raw).map_err(|_| "manifest JSON")?;
        if !matches!(
            m["compatibility"].as_str(),
            Some("v1-clean-bmp" | "v1-qrich-bmp")
        ) || m["minimum_reader"] != 2
            || m["units_per_nat"] != lueying_dict::v1::UNITS_PER_NAT
            || m["state"] != "last4-le-zero-pad"
            || m["isa"] != "scalar"
            || m["dependencies"] != json!({"language.lym":["base.lyb"]})
            || m["licenses"].as_object().is_none_or(|x| x.is_empty())
            || m["build"]
                .as_str()
                .is_none_or(|s| s.len() != 64 || !s.bytes().all(|b| b.is_ascii_hexdigit()))
            || m["reading_source"] != hex(&sha(include_bytes!("../../../dict/data/readings.tsv")))
            || m["punctuation"] != hex(&sha(PUNCTUATION))
            || m["layouts"]
                != hex(&sha(include_bytes!(
                    "../../../../extensions/shuangpin/layouts.json"
                )))
            || [
                "brain",
                "table_sha",
                "calibration",
                "model_sha",
                "probe_sha",
            ]
            .iter()
            .any(|k| m.get(*k).is_some())
        {
            return Err("manifest compatibility");
        }
        if m.get("generation_id")
            .is_some_and(|n| n.as_u64().is_none_or(|n| n == 0))
        {
            return Err("invalid generation_id");
        }
        Ok(m)
    }

    /// A numbered deployment may additionally pin the directory sequence.
    // `generation_id` is a JSON number; its Display form is the decimal
    // directory name, so the owned comparison is intentional (`n != name`
    // would compare it as a JSON string and never match numbers).
    #[allow(clippy::cmp_owned)]
    pub fn check_directory(&self, name: &str) -> Result<(), &'static str> {
        if let Some(n) = self.0.get("generation_id")
            && n.to_string() != name
        {
            return Err("generation_id mismatch");
        }
        Ok(())
    }

    pub fn load<'a>(
        &self,
        base: &'a [u8],
        language: &'a [u8],
    ) -> Result<Generation<'a>, &'static str> {
        let m = &self.0;
        if !(112..=536870912).contains(&base.len())
            || !(112..=536870912).contains(&language.len())
            || base[24..104] != language[24..104]
            || hex(&base[24..40]) != m["generation"]
            || hex(&base[40..72]) != m["token"]
            || hex(&base[72..104]) != m["reading"]
        {
            return Err("generation header");
        }
        let digests = [sha(base), sha(language)];
        if m["files"]
            != json!({
                "base.lyb":{"length":base.len(),"sha256":hex(&digests[0])},
                "language.lym":{"length":language.len(),"sha256":hex(&digests[1])}
            })
        {
            return Err("file length or sha256 mismatch");
        }

        let (lex, stat) = paired(base, language, [0; 32])?;
        let index = lex.base.as_ref().ok_or("missing index")?;
        let ids: BTreeMap<_, _> = index.syllables().collect();
        if hex(&token_digest(index)) != m["token"]
            || hex(&sha(&serde_json::to_vec(&ids).unwrap())) != m["syllables"]
        {
            return Err("token or syllable digest");
        }

        let parts = stat.lm.as_ref().ok_or("missing language")?.components();
        let mut components = json!({});
        for (i, data) in parts.iter().enumerate().filter(|(_, b)| !b.is_empty()) {
            components[(28 + i).to_string()] =
                json!({"length":data.len(),"sha256":hex(&sha(data))});
        }
        if base[12..16] != 14u32.to_le_bytes() {
            return Err("unexpected base section");
        }
        if language[12..16] != (7 + components.as_object().unwrap().len() as u32).to_le_bytes() {
            return Err("unexpected language section");
        }
        let brain = if m["compatibility"] == "v1-qrich-bmp" {
            // Stage 2 uncalibrated fixtures only, never eligible for release.
            if m["thresholds"] != "uncalibrated"
                || components != json!({})
                || m.get("probes").is_some_and(|v| v != &json!([]))
                || m.get("components").is_some()
                || m.get("calibration_id").is_some()
            {
                return Err("invalid baseline fixture");
            }
            LoadedBrain::Stat(Box::new(stat))
        } else {
            if components != m["components"] {
                return Err("component digest or set");
            }
            let [_, table, model, vocab, _] = parts;
            if hex(table.get(8..40).ok_or("missing calibration")?) != m["calibration_id"] {
                return Err("calibration id");
            }
            if model.is_empty() {
                if m["thresholds"] != "stat-ladder2048-lyc1"
                    || m["probes"] != json!([])
                    || !m["neural_tokenizer"].is_null()
                    || m["feature_schema"] != hex(&sha(b"margin-ladder-2048-256x16-v3"))
                {
                    return Err("statistical contract");
                }
            } else if m["thresholds"] != "neural-lyc1"
                || m["probes"] != json!([28, 32])
                || m["neural_tokenizer"] != hex(&sha(vocab))
                || m["feature_schema"] != hex(model.get(64..96).ok_or("model header")?)
            {
                return Err("neural contract");
            }
            // Raw GPU-kit collection may precede calibration. A deployed
            // generation always needs usable calibration evidence.
            let loaded = assemble(stat)?;
            if let LoadedBrain::Neural(net) = &loaded
                && net.stat().calibration.validated.is_empty()
            {
                return Err("empty neural calibration");
            }
            loaded
        };
        Ok(Generation {
            lex,
            brain,
            digests,
        })
    }
}
