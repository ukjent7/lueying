//! Online release selection and bounded retirement. The verification key belongs to the server build, never the asset directory.
use super::*;
use brain_neural::{Bundle, Probe};
use ed25519_dalek::{Signature, VerifyingKey};
use serde_json::Value;
use std::{
    fs::File,
    path::Path,
    sync::{Arc, Mutex, Weak},
};

pub struct Generation<'a> {
    template: Mutex<Engine<'a>>,
    base: Digest,
    language: Digest,
    storage: Option<Arc<Files>>,
}
struct Files {
    // Large immutable assets stay file-backed. This removes the load-time
    // Vec<u8> copy and lets the OS reclaim cold pages between generations.
    base: memmap2::Mmap,
    language: memmap2::Mmap,
    manifest: Value,
}

/// The only lifetime extension used by the release loader. `Generation` keeps
/// the owning `Arc<Files>` in `storage`, and every engine fork keeps its
/// generation lease, so the view cannot outlive the allocation it references.
#[inline]
fn stable_files_view(files: &Arc<Files>) -> &'static Files {
    // SAFETY: the Arc allocation is immutable and retained by Generation::storage.
    unsafe { &*Arc::as_ptr(files) }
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
            let file = File::open(dir.join(name)).ok()?;
            let len = file.metadata().ok()?.len();
            if len > max {
                return None;
            }
            // SAFETY: the mapping owns the file descriptor-independent view and
            // Files keeps it alive for every parsed generation.
            unsafe { memmap2::Mmap::map(&file).ok() }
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
            storage: None,
            template: Mutex::new(engine),
            base: sha(&self.base),
            language: sha(&self.language),
        })
    }
}

// Only Releases can own a self-borrowing template. Neither the template nor
// its fork is exported. Compositions keep a strong lease until engine drop.
pub struct Releases {
    pub(super) personal: personal::Personal,
    current: Mutex<Arc<Generation<'static>>>,
    retiring: Mutex<(u64, Weak<Generation<'static>>)>,
}
impl Releases {
    fn load(dir: &Path, key: Digest, fixture: bool) -> Option<Arc<Generation<'static>>> {
        let files = Arc::new(Files::open(dir, key, fixture)?);
        let view = stable_files_view(&files);
        let mut g = view.generation()?;
        g.storage = Some(files);
        Some(Arc::new(g))
    }
    fn new(g: Arc<Generation<'static>>, n: u64) -> Self {
        Self {
            personal: personal::Personal::empty(profile::ProfileStateKind::Volatile),
            current: Mutex::new(g),
            retiring: Mutex::new((n, Weak::new())),
        }
    }
    pub fn model(&self) -> &'static str {
        self.current().model()
    }
    pub fn watermark(&self) -> u64 {
        self.personal
            .snapshot()
            .1
            .map_or(0, |b| b.deletion_watermark.0)
    }
    pub fn profile_status(
        &self,
    ) -> (
        profile::ProfileStateKind,
        crate::memory_store::DurabilityAckLevel,
    ) {
        self.personal.status()
    }
    pub(super) fn current(&self) -> Arc<Generation<'static>> {
        self.current.lock().unwrap().clone()
    }
    // Immutable decimal release directories. A pending directory stays on
    // disk, no third mapping or partially validated engine can be published.
    fn scan(&self, root: &Path, key: Digest, fixture: bool) {
        let mut state = self.retiring.lock().unwrap();
        if state.1.strong_count() != 0 {
            return;
        }
        for (n, path) in candidates(root).into_iter().rev() {
            if n <= state.0 {
                break;
            }
            if let Some(g) = Self::load(&path, key, fixture) {
                let mut live = self.current.lock().unwrap();
                *state = (n, Arc::downgrade(&live));
                *live = g;
                break;
            }
        }
    }
    pub fn configured() -> Option<Arc<Self>> {
        let root = std::path::PathBuf::from(std::env::var_os("LUEYING_V1_RELEASE")?);
        let key = digest(option_env!("LUEYING_V1_PUBLIC_KEY")?)?;
        let (n, g) = candidates(&root)
            .into_iter()
            .rev()
            .find_map(|(n, p)| Some((n, Self::load(&p, key, false)?)))
            .or_else(|| Some((0, Self::load(&root, key, false)?)))?;
        let mut manager = Self::new(g, n);
        manager.personal = personal::Personal::configured();
        let manager = Arc::new(manager);
        let weak = Arc::downgrade(&manager);
        std::thread::Builder::new()
            .name("v1-releases".into())
            .spawn(move || {
                loop {
                    std::thread::sleep(std::time::Duration::from_secs(3));
                    let Some(m) = weak.upgrade() else { break };
                    m.scan(&root, key, false);
                }
            })
            .ok()?;
        Some(manager)
    }
    #[cfg(debug_assertions)]
    pub fn test_fixture(dir: &Path) -> Option<Arc<Self>> {
        let key = digest(&std::fs::read_to_string(dir.join("test.pub")).ok()?)?;
        Some(Arc::new(Self::new(Self::load(dir, key, true)?, 0)))
    }
    #[cfg(test)]
    fn open_root_for_test(root: &Path, key: Digest, fixture: bool) -> Option<(u64, Arc<Self>)> {
        let (n, g) = candidates(root)
            .into_iter()
            .rev()
            .find_map(|(n, p)| Some((n, Self::load(&p, key, fixture)?)))?;
        Some((n, Arc::new(Self::new(g, n))))
    }
    #[cfg(test)]
    fn rollback_to_highest_trusted(&self, root: &Path, key: Digest, fixture: bool) -> Option<u64> {
        let mut state = self.retiring.lock().unwrap();
        if state.1.strong_count() != 0 {
            return None;
        }
        for (n, path) in candidates(root).into_iter().rev() {
            if let Some(g) = Self::load(&path, key, fixture) {
                let mut live = self.current.lock().unwrap();
                *state = (n, Arc::downgrade(&live));
                *live = g;
                return Some(n);
            }
        }
        None
    }
}
fn candidates(root: &Path) -> std::collections::BTreeMap<u64, std::path::PathBuf> {
    std::fs::read_dir(root)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let n = e.file_name().to_str()?.parse::<u64>().ok()?;
            (n > 0
                && e.file_name() == std::ffi::OsStr::new(&n.to_string())
                && e.file_type().ok()?.is_dir())
            .then(|| (n, e.path()))
        })
        .collect()
}
impl<'a> Generation<'a> {
    pub fn model(&self) -> &'static str {
        match &*self.template.lock().unwrap() {
            Engine::Idle => unreachable!(),
            Engine::Stat(_) => "StatBrain",
            Engine::Neural(_) => "SharedNeuralBrain",
        }
    }
}
impl Generation<'static> {
    pub(super) fn begin(self: &Arc<Self>, mut stamp: InputStamp) -> Composition<'static> {
        stamp.assets = self.base;
        stamp.brain = self.language;
        let (engine, brain) = match &*self.template.lock().unwrap() {
            Engine::Idle => unreachable!(),
            Engine::Stat(e) => (Engine::Stat(e.fork()), e.contract()),
            Engine::Neural(e) => (Engine::Neural(e.fork()), e.contract()),
        };
        Composition {
            lease: Some(self.clone()),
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
    fn rotation_matrix() {
        use lueying_protocol::{KeyMsg, Request};
        let dir = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap()).join("stat");
        use ed25519_dalek::{Signer, SigningKey};
        let signing = SigningKey::from_bytes(&[42; 32]);
        let key = signing.verifying_key().to_bytes();
        let root = tempfile::tempdir().unwrap();
        let stage = |n: &str| {
            let dst = root.path().join(n);
            std::fs::create_dir(&dst).unwrap();
            let mut m: Value =
                serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
            let generation = [n.as_bytes()[0]; 16];
            m["generation"] = hex(&generation).into();
            for name in ["base.lyb", "language.lym"] {
                let mut bytes = std::fs::read(dir.join(name)).unwrap();
                bytes[24..40].copy_from_slice(&generation);
                m["files"][name]["sha256"] = hex(&sha(&bytes)).into();
                std::fs::write(dst.join(name), bytes).unwrap();
            }
            let raw = serde_json::to_vec(&m).unwrap();
            std::fs::write(dst.join("manifest.sig"), signing.sign(&raw).to_bytes()).unwrap();
            std::fs::write(dst.join("manifest.json"), raw).unwrap();
        };
        let mgr = Releases::test_fixture(&dir).unwrap();
        let first = Arc::downgrade(&mgr.current());
        let mut h = Service::new(&mgr, 1, 2, 3);
        let keypress = |h: &mut Service, key| {
            h.handle(
                &Request::Key { session: 1, key },
                Grant {
                    select: true,
                    ..Default::default()
                },
            )
        };
        keypress(&mut h, KeyMsg::Letter('n'));
        stage("1");
        mgr.scan(root.path(), key, true);
        let second = Arc::downgrade(&mgr.current());
        assert_ne!(
            first.upgrade().unwrap().base,
            second.upgrade().unwrap().base
        );
        assert_eq!(keypress(&mut h, KeyMsg::Letter('i')).preedit, "ni");
        stage("2");
        std::fs::create_dir(root.path().join("3")).unwrap();
        mgr.scan(root.path(), key, true);
        assert_eq!(mgr.retiring.lock().unwrap().0, 1);
        let mut newer = Service::new(&mgr, 2, 3, 4);
        keypress(&mut newer, KeyMsg::Letter('n'));
        keypress(&mut h, KeyMsg::Esc);
        assert!(first.upgrade().is_none());
        mgr.scan(root.path(), key, true);
        assert_eq!(mgr.retiring.lock().unwrap().0, 2);
        assert_ne!(second.upgrade().unwrap().language, mgr.current().language);
        drop(newer);
        assert!(second.upgrade().is_none());
    }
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
        let mut h = Service::new(&Releases::test_fixture(&dir).unwrap(), 1, 2, 3);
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
        // Assets are read-only mappings. Corruption is rejected before a
        // mapping is published by `Files::open`, so a live generation cannot
        // be mutated underneath the parser.
        assert!(f.generation().is_some());
    }

    #[test]
    #[ignore = "signed local fixture"]
    fn v1_rollback_drill_generations() {
        use ed25519_dalek::{Signer, SigningKey};
        use lueying_protocol::{KeyMsg, Request};

        let dir = std::path::PathBuf::from(std::env::var_os("V1_ASSETS").unwrap()).join("stat");
        let signing = SigningKey::from_bytes(&[73; 32]);
        let key = signing.verifying_key().to_bytes();
        let root = tempfile::tempdir().unwrap();

        let stage = |n: &str, gen_byte: u8| {
            let dst = root.path().join(n);
            let _ = std::fs::remove_dir_all(&dst);
            std::fs::create_dir_all(&dst).unwrap();
            let mut m: Value =
                serde_json::from_slice(&std::fs::read(dir.join("manifest.json")).unwrap()).unwrap();
            let generation = [gen_byte; 16];
            m["generation"] = hex(&generation).into();
            for name in ["base.lyb", "language.lym"] {
                let mut bytes = std::fs::read(dir.join(name)).unwrap();
                bytes[24..40].copy_from_slice(&generation);
                m["files"][name]["sha256"] = hex(&sha(&bytes)).into();
                std::fs::write(dst.join(name), bytes).unwrap();
            }
            let raw = serde_json::to_vec(&m).unwrap();
            std::fs::write(dst.join("manifest.sig"), signing.sign(&raw).to_bytes()).unwrap();
            std::fs::write(dst.join("manifest.json"), raw).unwrap();
        };

        let press = |h: &mut Service, key| {
            h.handle(
                &Request::Key { session: 1, key },
                Grant {
                    select: true,
                    ..Default::default()
                },
            )
        };
        let type_word = |h: &mut Service, raw: &str| {
            let mut reply = Default::default();
            for ch in raw.chars() {
                reply = press(h, KeyMsg::Letter(ch));
            }
            reply
        };

        // 1. Stage generation N (=1) and open Releases from root.
        stage("1", b'A');
        let (active_n, mgr) = Releases::open_root_for_test(root.path(), key, true).unwrap();
        assert_eq!(active_n, 1);
        let gen_n_base = mgr.current().base;
        let gen_n_ref = Arc::downgrade(&mgr.current());
        let mut active_on_n = Service::new(&mgr, 1, 2, 3);
        assert_eq!(type_word(&mut active_on_n, "ni").preedit, "ni");
        println!("DRILL_ASSERT gen_n_loaded pass gen=1");

        // 2. Stage corrupt N+1 (=2) variants: bad signature, tampered language.lym, mixed generation ID.
        stage("2", b'B');
        std::fs::write(root.path().join("2/manifest.sig"), [0u8; 64]).unwrap();
        mgr.scan(root.path(), key, true);
        assert_eq!(mgr.current().base, gen_n_base);
        assert_eq!(mgr.retiring.lock().unwrap().0, 1);

        stage("2", b'B');
        {
            use std::io::Write;
            std::fs::OpenOptions::new()
                .write(true)
                .open(root.path().join("2/language.lym"))
                .unwrap()
                .write_all(b"CORRUPT")
                .unwrap();
        }
        mgr.scan(root.path(), key, true);
        assert_eq!(mgr.current().base, gen_n_base);

        // Mixed generation: base.lyb from gen 1 placed into gen 2 directory.
        stage("2", b'B');
        std::fs::copy(
            root.path().join("1/base.lyb"),
            root.path().join("2/base.lyb"),
        )
        .unwrap();
        mgr.scan(root.path(), key, true);
        assert_eq!(mgr.current().base, gen_n_base);

        // Active composition on N finishes cleanly without interruption.
        let finish_n = type_word(&mut active_on_n, "hao");
        assert!(finish_n.candidates.iter().any(|c| c == "你好"));
        press(&mut active_on_n, KeyMsg::Esc);
        println!("DRILL_ASSERT corrupt_n_plus_1_rejected pass kept_gen=1");

        // 3. Stage valid N+1 (=2) while an active composition holds a lease on N.
        assert_eq!(type_word(&mut active_on_n, "ni").preedit, "ni");
        stage("2", b'B');
        mgr.scan(root.path(), key, true);
        assert_eq!(mgr.retiring.lock().unwrap().0, 2);
        let gen_n1_base = mgr.current().base;
        let gen_n1_ref = Arc::downgrade(&mgr.current());
        assert_ne!(gen_n1_base, gen_n_base);
        // Active composition still holds gen N lease and completes cleanly.
        assert!(gen_n_ref.upgrade().is_some());
        let reply_n_leased = type_word(&mut active_on_n, "hao");
        assert!(reply_n_leased.candidates.iter().any(|c| c == "你好"));
        press(&mut active_on_n, KeyMsg::Esc);
        drop(active_on_n);
        assert!(gen_n_ref.upgrade().is_none());
        println!("DRILL_ASSERT active_composition_kept_n_on_switchover pass switched_to=2");

        // 4. Online rollback N+1 -> N while an active composition holds N+1.
        let mut active_on_n1 = Service::new(&mgr, 2, 3, 4);
        assert_eq!(type_word(&mut active_on_n1, "ni").preedit, "ni");
        // Invalidate/corrupt N+1 on disk (simulating defective N+1 being pulled / power-cut).
        std::fs::write(root.path().join("2/manifest.sig"), [0xFFu8; 64]).unwrap();
        let rolled = mgr
            .rollback_to_highest_trusted(root.path(), key, true)
            .unwrap();
        assert_eq!(rolled, 1);
        assert_eq!(mgr.current().base, gen_n_base);

        // Active composition on N+1 still finishes safely; new composition immediately uses gen N.
        let mut post_rb = Service::new(&mgr, 3, 4, 5);
        let r_post = type_word(&mut post_rb, "nihao");
        assert!(r_post.candidates.iter().any(|c| c == "你好"));
        let r_n1 = type_word(&mut active_on_n1, "hao");
        assert!(r_n1.candidates.iter().any(|c| c == "你好"));
        press(&mut active_on_n1, KeyMsg::Esc);
        drop(active_on_n1);
        assert!(gen_n1_ref.upgrade().is_none());
        println!("DRILL_ASSERT online_rollback_n1_to_n pass active_gen=1");

        // 5. Cold restart recovery with corrupt N+1 still sitting beside valid N recovers N.
        let (recovered_n, restarted) =
            Releases::open_root_for_test(root.path(), key, true).unwrap();
        assert_eq!(recovered_n, 1);
        assert_eq!(restarted.current().base, gen_n_base);
        let mut fresh = Service::new(&restarted, 4, 5, 6);
        let r_fresh = type_word(&mut fresh, "nihao");
        assert!(r_fresh.candidates.iter().any(|c| c == "你好"));
        println!("DRILL_ASSERT restart_recovers_latest_trusted_gen pass recovered_gen=1");
    }
}
