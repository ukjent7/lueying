//! Shared optimistic snapshots. Session gates never migrate between connections.
use super::*;
use crate::memory_store::DurabilityAckLevel as Level;
#[cfg(any(test, windows))]
use crate::memory_store::{MemoryStore, v1_disk::Disk};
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
        match std::env::var("LUEYING_V1_PROFILE").as_deref() {
            Ok("volatile") => Self::empty(Kind::Volatile),
            #[cfg(windows)]
            Ok("durable") => std::env::var_os("LOCALAPPDATA")
                .map(std::path::PathBuf::from)
                .and_then(|p| Self::open(MemoryStore::new(p.join("lueying/profile-v1"))))
                .unwrap_or_else(|| Self::empty(Kind::Quarantined)),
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
            let user = root.join("user.tsv");
            if !user.is_file() || !root.join("memory").is_dir() {
                return None;
            }
            let mut bridge = ProfileBridge::new_legacy_active(&Default::default());
            let report = bridge
                .migrate_from_paths(
                    &user,
                    &MemoryStore::new(root.join("memory")),
                    crate::commit_coordinator::now_secs(),
                )
                .ok()?;
            if report.manual_expected != report.manual_migrated || report.auxiliary_tsv_lines != 0 {
                return None;
            }
            bridge.stop_legacy_writer().ok()?;
            bridge.activate_v1_writer().ok()?;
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
