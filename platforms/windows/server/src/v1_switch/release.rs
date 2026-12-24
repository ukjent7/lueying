//! Online release selection and bounded retirement. The optional verification key belongs to the server build, never the asset directory.
use super::*;
#[cfg(any(debug_assertions, test))]
use generation::public_key;
use generation::{Admission, LoadedBrain, Manifest};

use std::{
    fs::File,
    path::Path,
    sync::{Arc, Mutex, Weak},
};
#[cfg(test)]
use {generation::hex, serde_json::Value};

#[derive(Clone, Copy)]
enum Mode {
    Deployment(Admission),
    #[cfg(any(debug_assertions, test))]
    SignedFixture(Digest),
}
#[cfg(any(debug_assertions, test))]
fn test_mode(key: Digest, fixture: bool) -> Mode {
    if fixture {
        Mode::SignedFixture(key)
    } else {
        Mode::Deployment(Admission::Release(key))
    }
}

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
    manifest: Manifest,
}

/// The only lifetime extension used by the release loader. `Generation` keeps
/// the owning `Arc<Files>` in `storage`, and every engine fork keeps its
/// generation lease, so the view cannot outlive the allocation it references.
#[inline]
fn stable_files_view(files: &Arc<Files>) -> &'static Files {
    // SAFETY: the Arc allocation is immutable and retained by Generation::storage.
    unsafe { &*Arc::as_ptr(files) }
}
impl Files {
    #[cfg(test)]
    fn open(dir: &Path, key: Digest, fixture: bool) -> Option<Self> {
        Self::try_open(dir, test_mode(key, fixture)).ok()
    }
    fn try_open(dir: &Path, mode: Mode) -> Result<Self, String> {
        let read = |name: &str, max: u64| {
            let mut options = File::options();
            options.read(true);
            #[cfg(windows)]
            {
                // Deny concurrent writes for the life of the mapped generation.
                use std::os::windows::fs::OpenOptionsExt;
                options.share_mode(1); // FILE_SHARE_READ
            }
            let io_error = |e: std::io::Error| format!("{name}: {e}");
            let file = options.open(dir.join(name)).map_err(io_error)?;
            let len = file.metadata().map_err(io_error)?.len();
            if len > max {
                return Err(format!("{name}: {len} bytes exceeds {max}"));
            }
            // SAFETY: the mapping owns the file descriptor-independent view and
            // Files keeps it alive for every parsed generation.
            unsafe { memmap2::Mmap::map(&file) }.map_err(io_error)
        };
        let raw = read("manifest.json", 65536)?;
        let manifest = match mode {
            Mode::Deployment(Admission::Release(key)) => {
                Manifest::release(&raw, &read("manifest.sig", 64)?, key)?
            }
            Mode::Deployment(Admission::UnsignedCandidate) => {
                Manifest::unsigned_candidate(dir, &raw)?
            }
            #[cfg(any(debug_assertions, test))]
            Mode::SignedFixture(key) => Manifest::candidate(&raw, &read("manifest.sig", 64)?, key)?,
        };
        let name = dir
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("invalid release directory")?;
        manifest.check_directory(name)?;
        Ok(Self {
            base: read("base.lyb", 536870912)?,
            language: read("language.lym", 536870912)?,
            manifest,
        })
    }
    fn generation(&self) -> Result<Generation<'_>, &'static str> {
        let generation::Generation {
            lex,
            brain,
            digests: [base, language],
        } = self.manifest.load(&self.base, &self.language)?;
        let engine = match brain {
            LoadedBrain::Stat(b) => Engine::Stat(CandidateEngine::new(lex, *b, Default::default())),
            LoadedBrain::Neural(b) => {
                Engine::Neural(CandidateEngine::new(lex, *b, Default::default()))
            }
            LoadedBrain::Phrase(b) => {
                Engine::Phrase(CandidateEngine::new(lex, *b, Default::default()))
            }
        };
        Ok(Generation {
            storage: None,
            template: Mutex::new(engine),
            base,
            language,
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
    #[cfg(any(debug_assertions, test))]
    fn load(dir: &Path, key: Digest, fixture: bool) -> Option<Arc<Generation<'static>>> {
        Self::try_load(dir, test_mode(key, fixture)).ok()
    }
    fn try_load(dir: &Path, mode: Mode) -> Result<Arc<Generation<'static>>, String> {
        let files = Arc::new(Files::try_open(dir, mode)?);
        let view = stable_files_view(&files);
        let mut g = view.generation()?;
        g.storage = Some(files);
        Ok(Arc::new(g))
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
    pub fn flush_profile(&self) {
        self.personal.barrier();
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
        crate::v1_profile::DurabilityAckLevel,
    ) {
        self.personal.status()
    }
    pub(super) fn current(&self) -> Arc<Generation<'static>> {
        self.current.lock().unwrap().clone()
    }
    // Report the newest rejected generation even when a lower one is usable.
    // Keep only one diagnostic regardless of the number of directories.
    fn select(
        root: &Path,
        mode: Mode,
        after: u64,
        rejection: &mut Option<String>,
    ) -> Option<(u64, Arc<Generation<'static>>)> {
        let dirs = match candidates(root) {
            Ok(dirs) => dirs,
            Err(e) => {
                *rejection = Some(format!("release directory: {e}"));
                return None;
            }
        };
        for (n, path) in dirs.into_iter().rev() {
            if n <= after {
                break;
            }
            match Self::try_load(&path, mode) {
                Ok(g) => return Some((n, g)),
                Err(e) => {
                    rejection.get_or_insert_with(|| format!("generation {n}: {e}"));
                }
            }
        }
        None
    }
    #[cfg(test)]
    fn scan(&self, root: &Path, key: Digest, fixture: bool) {
        self.scan_with_diagnostics(root, test_mode(key, fixture), &mut None);
    }
    // Immutable decimal release directories. A pending directory stays on
    // disk, no third mapping or partially validated engine can be published.
    fn scan_with_diagnostics(&self, root: &Path, mode: Mode, previous: &mut Option<String>) {
        let mut state = self.retiring.lock().unwrap();
        if state.1.strong_count() != 0 {
            return;
        }
        let mut rejection = None;
        if let Some((n, g)) = Self::select(root, mode, state.0, &mut rejection) {
            let mut live = self.current.lock().unwrap();
            *state = (n, Arc::downgrade(&live));
            *live = g;
        }
        if rejection != *previous
            && let Some(reason) = &rejection
        {
            println!("V1 拒绝更新: {reason}，当前代 {}", state.0);
        }
        *previous = rejection;
    }
    fn initial(
        root: &Path,
        admission: Admission,
        rejection: &mut Option<String>,
    ) -> Result<(u64, Arc<Generation<'static>>), String> {
        if let Some(selected) = Self::select(root, Mode::Deployment(admission), 0, rejection) {
            return Ok(selected);
        }
        // An explicit override can point directly at a generation directory.
        let g = Self::try_load(root, Mode::Deployment(admission)).map_err(|e| {
            match rejection.as_ref() {
                Some(reason) => format!("{reason}; release root: {e}"),
                None => format!("release root: {e}"),
            }
        })?;
        Ok((0, g))
    }

    pub fn configured() -> Result<Arc<Self>, String> {
        let root = match std::env::var_os("LUEYING_V1_RELEASE") {
            Some(root) => root,
            None => std::env::current_exe()
                .map_err(|e| e.to_string())?
                .with_file_name("v1")
                .into_os_string(),
        };
        if root.is_empty() {
            return Err("empty LUEYING_V1_RELEASE".into());
        }
        let root = std::path::PathBuf::from(root);
        let key = option_env!("LUEYING_V1_PUBLIC_KEY");
        if let Some(runtime) = std::env::var_os("LUEYING_V1_PUBLIC_KEY")
            && !key.is_some_and(|k| runtime.eq_ignore_ascii_case(std::ffi::OsStr::new(k)))
        {
            return Err("LUEYING_V1_PUBLIC_KEY must match the server build key".into());
        }
        let admission = Admission::configured(
            key,
            std::env::var("LUEYING_V1_ALLOW_CANDIDATE").as_deref() == Ok("1"),
        )
        .map_err(|e| format!("LUEYING_V1_PUBLIC_KEY: {e}"))?;
        let mut rejection = None;
        let (n, g) = Self::initial(&root, admission, &mut rejection)
            .map_err(|e| format!("{}: {e}", root.display()))?;
        if let Some(reason) = &rejection {
            println!("V1 准入警告: {reason}，已验证代 {n}");
        }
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
                    m.scan_with_diagnostics(&root, Mode::Deployment(admission), &mut rejection);
                }
            })
            .map_err(|e| format!("v1-releases watcher: {e}"))?;
        Ok(manager)
    }
    #[cfg(any(debug_assertions, test))]
    pub fn test_fixture(dir: &Path) -> Option<Arc<Self>> {
        let key = public_key(&std::fs::read_to_string(dir.join("test.pub")).ok()?).ok()?;
        Some(Arc::new(Self::new(Self::load(dir, key, true)?, 0)))
    }
    #[cfg(test)]
    fn open_root_for_test(root: &Path, key: Digest, fixture: bool) -> Option<(u64, Arc<Self>)> {
        let (n, g) = Self::select(root, test_mode(key, fixture), 0, &mut None)?;
        Some((n, Arc::new(Self::new(g, n))))
    }
    #[cfg(test)]
    fn rollback_to_highest_trusted(&self, root: &Path, key: Digest, fixture: bool) -> Option<u64> {
        let mut state = self.retiring.lock().unwrap();
        if state.1.strong_count() != 0 {
            return None;
        }
        for (n, path) in candidates(root).ok()?.into_iter().rev() {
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
fn candidates(root: &Path) -> std::io::Result<std::collections::BTreeMap<u64, std::path::PathBuf>> {
    let mut dirs = std::collections::BTreeMap::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(n) = name.to_str().and_then(|s| s.parse::<u64>().ok()) else {
            continue;
        };
        if n > 0 && name == std::ffi::OsStr::new(&n.to_string()) && entry.file_type()?.is_dir() {
            dirs.insert(n, entry.path());
        }
    }
    Ok(dirs)
}
impl<'a> Generation<'a> {
    pub fn model(&self) -> &'static str {
        match &*self.template.lock().unwrap() {
            Engine::Idle => unreachable!(),
            Engine::Stat(_) => "StatBrain",
            Engine::Neural(_) => "SharedNeuralBrain",
            Engine::Phrase(_) => "PhraseBrain",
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
            Engine::Phrase(e) => (Engine::Phrase(e.fork()), e.contract()),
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
#[path = "c1_engine.rs"]
mod c1_engine;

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
        let key = public_key(&std::fs::read_to_string(dir.join("test.pub")).unwrap()).unwrap();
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
        assert!(Releases::load(tmp.path(), key, true).is_none());
        let f = Files::open(&dir, key, true).unwrap();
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
