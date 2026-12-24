//! Shared optimistic snapshots. Session gates never migrate between connections.
use super::*;
#[cfg(any(test, windows))]
use crate::memory_store::{MemoryStore, v1_disk::Disk};
use crate::v1_profile::DurabilityAckLevel as Level;
use profile::{DurableProfileBackup as Backup, ProfileStateKind as Kind};
use std::sync::{Arc, Mutex, mpsc::SyncSender};
// Each accepted job is a lease until the FIFO barrier. The session lock
// closes admission before waiting. The worker alone advances the disk cursor.
type Job = (u64, Epoch, Epoch, Arc<Backup>, bool);
pub(super) struct Personal {
    pub salt: [u8; 16],
    state: Arc<Mutex<(Kind, Level, u64)>>,
    latest: Mutex<(u64, Option<Arc<Backup>>)>,
    tx: Option<SyncSender<Option<Job>>>,
    barrier: Mutex<Option<std::sync::mpsc::Receiver<()>>>,
}
// Only the installed, non-isolated Windows service may opt in by default.
// An explicit setting (including invalid/non-Unicode input) always wins.
#[cfg(any(windows, test))]
fn use_durable(setting: Option<&std::ffi::OsStr>, installed: bool, isolated: bool) -> bool {
    match setting {
        Some(value) => value == "durable",
        None => installed && !isolated,
    }
}

#[cfg(windows)]
fn known_folder(id: &windows::core::GUID) -> Option<std::path::PathBuf> {
    use std::os::windows::ffi::OsStringExt;
    use windows::Win32::{System::Com::CoTaskMemFree, UI::Shell::SHGetKnownFolderPath};
    // The shell allocates a NUL-terminated path for the current user.
    let raw = unsafe { SHGetKnownFolderPath(id, Default::default(), None) }.ok()?;
    let path = std::ffi::OsString::from_wide(unsafe { raw.as_wide() });
    unsafe { CoTaskMemFree(Some(raw.0.cast())) };
    Some(path.into())
}

#[cfg(windows)]
fn installed_service() -> bool {
    use windows::Win32::UI::Shell::FOLDERID_ProgramFiles;
    let Some(root) = known_folder(&FOLDERID_ProgramFiles) else {
        return false;
    };
    let expected = root.join("lueying/lueying-server.exe");
    std::env::current_exe().is_ok_and(|exe| {
        expected
            .canonicalize()
            .is_ok_and(|path| exe.canonicalize().is_ok_and(|actual| actual == path))
            && exe.with_file_name("lueying-user.exe").is_file()
            && exe.with_file_name("lueying_tsf.dll").is_file()
            && exe.with_file_name("v1").is_dir()
    })
}

#[cfg(windows)]
fn isolated_environment() -> bool {
    cfg!(test)
        || [
            "LUEYING_PIPE_SUFFIX",
            "LUEYING_CONFIG",
            "LUEYING_V1_RELEASE",
            "LUEYING_V1_IMPORT",
            "LUEYING_INSTALL_DIR",
            "LUEYING_ISOLATED_UI",
            "LUEYING_SERVER_NO_UI",
        ]
        .iter()
        .any(|key| std::env::var_os(key).is_some())
}

#[cfg(windows)]
fn local_root(explicit: bool) -> Option<std::path::PathBuf> {
    use std::path::{Component, PathBuf, Prefix};
    let path = PathBuf::from(std::env::var_os("LOCALAPPDATA")?);
    if !explicit {
        // Never silently switch an isolated LOCALAPPDATA to the real user's profile.
        let known = known_folder(&windows::Win32::UI::Shell::FOLDERID_LocalAppData)?;
        if known.canonicalize().ok()? != path.canonicalize().ok()? {
            return None;
        }
    }
    let Component::Prefix(prefix) = path.components().next()? else {
        return None;
    };
    (path.is_absolute() && matches!(prefix.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
        .then_some(path)
}

impl Personal {
    pub fn empty(kind: Kind) -> Self {
        Self {
            salt: [0; 16],
            state: Arc::new(Mutex::new((kind, Level::default(), 0))),
            latest: Mutex::new((0, None)),
            tx: None,
            barrier: Mutex::new(None),
        }
    }
    pub fn configured() -> Self {
        match std::env::var_os("LUEYING_V1_PROFILE").as_deref() {
            Some(v) if v == "volatile" => Self::empty(Kind::Volatile),
            #[cfg(windows)]
            setting if use_durable(setting, installed_service(), isolated_environment()) => {
                local_root(setting.is_some())
                    .and_then(|p| Self::open(MemoryStore::new(p.join("lueying/profile-v1"))))
                    .unwrap_or_else(|| Self::empty(Kind::Quarantined))
            }
            _ => Self::empty(Kind::Disabled),
        }
    }
    #[cfg(any(test, windows))]
    pub fn open(store: MemoryStore) -> Option<Self> {
        use std::sync::mpsc::sync_channel;
        let (mut disk, mut loaded) = Disk::open(store).ok()?;
        if loaded.is_none()
            && let Some(root) = std::env::var_os("LUEYING_V1_IMPORT")
        {
            let root = std::path::PathBuf::from(root);
            let manual = std::fs::read_to_string(root.join("user.tsv")).ok()?;
            let mut bridge = ProfileBridge::new(&Default::default());
            bridge.import_manual(&manual).ok()?;
            let data = bridge.export_backup();
            disk.save(&data, false, || Some(())).ok()?;
            loaded = Some(data);
        }
        let mut p = Self::empty(Kind::Ready);
        p.salt = disk.domain_salt();
        p.latest.get_mut().unwrap().1 = loaded.map(Arc::new);
        let state = p.state.clone();
        let (tx, rx) = sync_channel::<Option<Job>>(4);
        let (done, wait) = sync_channel(0);
        p.tx = Some(tx);
        *p.barrier.get_mut().unwrap() = Some(wait);
        std::thread::Builder::new()
            .name("v1-profile".into())
            .spawn(move || {
                while let Ok(job) = rx.recv() {
                    let Some((version, permission, floor, b, purge)) = job else {
                        if done.send(()).is_err() {
                            break;
                        }
                        continue;
                    };
                    if state.lock().unwrap().0 != Kind::Ready {
                        continue;
                    }
                    let result = disk.save(&b, purge, || {
                        let gate = state.lock().unwrap();
                        (gate.0 == Kind::Ready
                            && gate.2 + 1 == version
                            && permission == b.permission_epoch
                            && floor == b.deletion_watermark)
                            .then_some(gate)
                    });
                    *state.lock().unwrap() = match result {
                        Ok(level) => (Kind::Ready, level, version),
                        Err(err) => {
                            eprintln!("V1 profile quarantined: {err:?}");
                            (Kind::Quarantined, Level::default(), 0)
                        }
                    };
                }
            })
            .ok()?;
        Some(p)
    }
    pub fn barrier(&self) {
        if let Some(tx) = &self.tx {
            let guard = self.barrier.lock().unwrap();
            if tx.send(None).is_err() || guard.as_ref().unwrap().recv().is_err() {
                *self.state.lock().unwrap() = (Kind::Quarantined, Level::default(), 0);
            }
        }
    }
    pub fn status(&self) -> (Kind, Level) {
        let latest = self.latest.lock().unwrap().0;
        let (kind, level, committed) = *self.state.lock().unwrap();
        (
            kind,
            if latest == committed {
                level
            } else {
                Level::default()
            },
        )
    }
    pub fn snapshot(&self) -> (u64, Option<Arc<Backup>>) {
        self.latest.lock().unwrap().clone()
    }
    pub fn publish(&self, version: &mut u64, mut data: Backup, purge: bool) -> bool {
        let mut live = self.latest.lock().unwrap();
        if live.0 != *version || self.state.lock().unwrap().0 != Kind::Ready {
            return false;
        }
        for f in &mut data.auto_facts {
            // Single-session explicit reselection is local to the live view.
            f.explicit_reselect = false;
            if f.sessions.len() < 2 {
                f.promoted = false;
            }
        }
        let b = Arc::new(data);
        let tx = self.tx.as_ref().unwrap();
        let job = Some((
            *version + 1,
            b.permission_epoch,
            b.deletion_watermark,
            b.clone(),
            purge,
        ));
        if purge {
            if tx.send(job).is_err() {
                *self.state.lock().unwrap() = (Kind::Quarantined, Level::default(), 0);
                return false;
            }
        } else if tx.try_send(job).is_err() {
            return false;
        }
        live.0 += 1;
        live.1 = Some(b);
        *version = live.0;
        if purge {
            self.barrier()
        }
        self.state.lock().unwrap().0 == Kind::Ready
    }
}

#[test]
fn only_plain_installs_default_to_durable() {
    assert!(use_durable(None, true, false));
    assert!(!use_durable(None, false, false));
    assert!(!use_durable(None, true, true));
    for v in ["disabled", "off", "volatile", "", "typo"] {
        assert!(!use_durable(Some(v.as_ref()), true, false));
    }
    assert!(use_durable(Some("durable".as_ref()), false, true));
}
