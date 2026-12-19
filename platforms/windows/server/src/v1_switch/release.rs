//! Startup switch. The verification key belongs to the server build, never the asset directory.
use super::*;
use brain_neural::{Bundle, Probe};
use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::Value;
use std::{
    io::Read,
    path::Path,
    sync::{Mutex, OnceLock},
};

pub struct Generation<'a> {
    template: Mutex<Engine<'a>>,
    base: Digest,
    language: Digest,
}
struct Files {
    base: Vec<u8>,
    language: Vec<u8>,
    manifest: Value,
}
fn digest(s: &str) -> Option<Digest> {
    if s.len() != 64 || !s.is_ascii() {
        return None;
    }
    let mut d = [0; 32];
    for (i, b) in d.iter_mut().enumerate() {
        *b = u8::from_str_radix(&s[i * 2..i * 2 + 2], 16).ok()?;
    }
    Some(d)
}
fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}
impl Files {
    fn open(dir: &Path, key: Digest, fixture: bool) -> Option<Self> {
        let read = |name: &str, max: u64| {
            let mut b = Vec::new();
            std::fs::File::open(dir.join(name))
                .ok()?
                .take(max + 1)
                .read_to_end(&mut b)
                .ok()?;
            (b.len() as u64 <= max).then_some(b)
        };
        let raw = read("manifest.json", 65536)?;
        let sig = Signature::from_slice(&read("manifest.sig", 64)?).ok()?;
        VerifyingKey::from_bytes(&key)
            .ok()?
            .verify_strict(&raw, &sig)
            .ok()?;
        let m: Value = serde_json::from_slice(&raw).ok()?;
        if m["compatibility"] != "v1-qrich-bmp"
            || m["minimum_reader"] != 2
            || m["units_per_nat"] != 512
            || m["state"] != "last4-le-zero-pad"
            || m["isa"] != "scalar"
            || m["release_allowed"] != (!fixture)
            || m["experimental"] != fixture
            || m["retraining_required"] != fixture
            || m["dependencies"]["language.lym"] != serde_json::json!(["base.lyb"])
            || m["licenses"].as_object()?.is_empty()
            || !fixture
                && m["licenses"]
                    .as_object()?
                    .values()
                    .any(|v| v["distribution"] != true)
            || digest(m["build"].as_str()?).is_none()
            || m["reading_source"]
                != hex(&sha(include_bytes!(
                    "../../../../../crates/dict/data/readings.tsv"
                )))
            || m["punctuation"]
                != hex(&sha(include_bytes!(
                    "../../../../../dict/v1/punctuation.txt"
                )))
            || m["layouts"]
                != hex(&sha(include_bytes!(
                    "../../../../../extensions/shuangpin/layouts.json"
                )))
        {
            return None;
        }
        let file = |name: &str| {
            let meta = &m["files"][name];
            let n = meta["length"].as_u64()?;
            if !(112..=536870912).contains(&n) {
                return None;
            }
            let b = read(name, n)?;
            (b.len() as u64 == n
                && hex(&sha(&b)) == meta["sha256"]
                && hex(&b[24..40]) == m["generation"]
                && hex(&b[40..72]) == m["token"]
                && hex(&b[72..104]) == m["reading"])
                .then_some(b)
        };
        Some(Self {
            base: file("base.lyb")?,
            language: file("language.lym")?,
            manifest: m,
        })
    }
    fn generation(&self) -> Option<Generation<'_>> {
        let m = &self.manifest;
        let (lex, stat) = paired(&self.base, &self.language, [0; 32]).ok()?;
        let index = lex.base.as_ref()?;
        let mut tokens = index.token_table().to_vec();
        tokens.extend([0, 0, 1, 0, 2, 0, 3, 0, 4, 0, 5, 0]);
        let ids: std::collections::BTreeMap<_, _> = index.syllables().collect();
        if hex(&sha(&tokens)) != m["token"]
            || hex(&sha(&serde_json::to_vec(&ids).ok()?)) != m["syllables"]
        {
            return None;
        }
        let [section28, model, table, vocab, inputs] = stat.lm.as_ref()?.optional_sections();
        let mut neural = None;
        let mut baseline = Some(stat);
        match m["thresholds"].as_str()? {
            "uncalibrated" => {}
            "LYC1" => {
                let id = digest(m["calibration"].as_str()?)?;
                let table_sha = digest(m["table_sha"].as_str()?)?;
                if model.is_empty() && m["brain"] == "stat" {
                    baseline.as_mut()?.calibration =
                        brain_stat::Calibration::parse(table, table_sha, id).unwrap_or_default();
                } else if m["brain"] == "LYN1" {
                    let probes: Vec<Probe> = serde_json::from_slice(inputs).unwrap_or_default();
                    let bundle = Bundle {
                        model,
                        table,
                        section28,
                        vocab,
                        probes: &probes,
                        table_sha,
                        calibration: id,
                        model_sha: digest(m["model_sha"].as_str()?)?,
                        probe_sha: digest(m["probe_sha"].as_str()?)?,
                    };
                    match NeuralBrain::load_bundle(baseline.take()?, bundle) {
                        Ok(n) => neural = Some(n),
                        Err((_, fallback)) => baseline = Some(fallback),
                    }
                }
            }
            _ => return None,
        }
        let engine = match neural {
            Some(n) => Engine::Neural(CandidateEngine::new(lex, n, Default::default())),
            None => Engine::Stat(CandidateEngine::new(lex, baseline?, Default::default())),
        };
        Some(Generation {
            template: Mutex::new(engine),
            base: sha(&self.base),
            language: sha(&self.language),
        })
    }
}
impl Generation<'static> {
    #[cfg(debug_assertions)]
    pub fn test_fixture(dir: &Path) -> Option<Self> {
        static TEST: OnceLock<Files> = OnceLock::new();
        let key = digest(&std::fs::read_to_string(dir.join("test.pub")).ok()?)?;
        TEST.set(Files::open(dir, key, true)?).ok()?;
        TEST.get()?.generation()
    }
    pub fn configured() -> Option<Self> {
        static FILES: OnceLock<Files> = OnceLock::new();
        let dir = std::env::var_os("LUEYING_V1_RELEASE")?;
        let key = digest(option_env!("LUEYING_V1_PUBLIC_KEY")?)?;
        FILES.set(Files::open(Path::new(&dir), key, false)?).ok()?;
        FILES.get()?.generation()
    }
}
impl<'a> Generation<'a> {
    pub fn model(&self) -> &'static str {
        match &*self.template.lock().unwrap() {
            Engine::Stat(_) => "StatBrain",
            Engine::Neural(_) => "SharedNeuralBrain",
        }
    }

    pub(super) fn begin(&self, mut stamp: InputStamp) -> Composition<'a> {
        stamp.assets = self.base;
        stamp.brain = self.language;
        let (engine, brain) = match &*self.template.lock().unwrap() {
            Engine::Stat(e) => (Engine::Stat(e.fork()), e.contract()),
            Engine::Neural(e) => (Engine::Neural(e.fork()), e.contract()),
        };
        Composition {
            active: Some(Session::new(stamp).unwrap()),
            engine,
            assets: Assets {
                digest: self.base,
                brain,
            },
            dispatch: Default::default(),
            privacy: PrivacyState::Unknown,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    #[ignore = "signed local fixture"]
    fn signed_matrix() {
        let dir = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap()).join("neural");
        let key = digest(&std::fs::read_to_string(dir.join("test.pub")).unwrap()).unwrap();
        assert!(Files::open(&dir, [0; 32], true).is_none());
        assert!(Files::open(&dir, key, false).is_none());
        let tmp = tempfile::tempdir().unwrap();
        for name in ["manifest.json", "manifest.sig", "base.lyb", "language.lym"] {
            std::fs::copy(dir.join(name), tmp.path().join(name)).unwrap();
        }
        use std::io::Write;
        std::fs::OpenOptions::new()
            .write(true)
            .open(tmp.path().join("language.lym"))
            .unwrap()
            .write_all(b"FAIL")
            .unwrap();
        assert!(Files::open(tmp.path(), key, true).is_none());
        let mut f = Files::open(&dir, key, true).unwrap();
        let g = f.generation().unwrap();
        assert!(matches!(*g.template.lock().unwrap(), Engine::Neural(_)));
        let mut h = Service::new(&g, 1, 2, 3);
        let mut r = Default::default();
        for c in "nihao".chars() {
            r = h.handle(
                &lueying_protocol::Request::Key {
                    session: 1,
                    key: lueying_protocol::KeyMsg::Letter(c),
                },
                Grant {
                    select: true,
                    ..Default::default()
                },
            );
        }
        assert!(!r.candidates.is_empty());
        drop(h);
        drop(g);
        f.manifest["calibration"] = hex(&[1; 32]).into();
        assert!(matches!(
            *f.generation().unwrap().template.lock().unwrap(),
            Engine::Stat(_)
        ));
        f.language[0] = 0;
        assert!(f.generation().is_none());
    }
}
