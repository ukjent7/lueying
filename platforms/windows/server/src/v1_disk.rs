//! Independent V1 namespace. The DPAPI ledger reserves each body invocation
//! before use and authenticates the committed slot and deletion floor.
use super::*;
use lueying_core::v1::{calibration::sha, profile::DurableProfileBackup as Backup};
use serde::{Deserialize, Serialize};
const HEAD: &str = "v1.head";
const FLOOR: &str = "v1.floor";
const MAX: usize = 16 << 20;
#[derive(Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
struct Head {
    magic: [u8; 4],
    store: [u8; 16],
    reserved: u64,
    generation: u64,
    floor: u64,
    hash: [u8; 32],
}
impl Head {
    fn slot(self) -> Slot {
        if self.generation % 2 == 1 {
            Slot::A
        } else {
            Slot::B
        }
    }
}
pub(crate) struct Disk {
    store: MemoryStore,
    _lock: LockGuard,
    head: Head,
}
type R<T> = Result<T, StoreError>;
impl Disk {
    fn verify_floor(&self, h: Head) -> R<()> {
        let bytes = bounded_read(&self.store.dir.join(FLOOR), BUDGET_MAX_BYTES)?
            .ok_or(StoreError::Decode)?;
        let plain = self.store.protector.open_ledger(&bytes)?;
        let (tag, id, generation, epoch): ([u8; 4], [u8; 16], u64, u64) =
            postcard::from_bytes(&plain).map_err(|_| StoreError::Decode)?;
        if tag != *b"LYD1" || id != h.store || generation > h.generation || epoch > h.floor {
            return Err(StoreError::Decode);
        }
        Ok(())
    }
    fn write_floor(&self, h: Head) -> R<DurabilityAckLevel> {
        let bytes = postcard::to_stdvec(&(*b"LYD1", h.store, h.generation, h.floor))
            .map_err(|_| StoreError::Decode)?;
        let sealed = self.store.protector.seal_ledger(&bytes)?;
        let ack = write_atomically(&self.store.dir.join(FLOOR), &sealed, false)?;
        self.verify_floor(h)?;
        Ok(ack)
    }
    pub(crate) fn domain_salt(&self) -> [u8; 16] {
        self.head.store
    }
    fn read_head(s: &MemoryStore) -> R<Option<Head>> {
        let Some(bytes) = bounded_read(&s.dir.join(HEAD), BUDGET_MAX_BYTES)? else {
            return Ok(None);
        };
        let head: Head = postcard::from_bytes(&s.protector.open_ledger(&bytes)?)
            .map_err(|_| StoreError::Decode)?;
        if head.magic != *b"LYP1"
            || head.reserved > INVOCATION_BUDGET_LIMIT
            || head.generation > head.reserved
        {
            return Err(StoreError::Decode);
        }
        Ok(Some(head))
    }
    fn publish(&mut self, h: Head) -> R<DurabilityAckLevel> {
        let bytes = self
            .store
            .protector
            .seal_ledger(&postcard::to_stdvec(&h).map_err(|_| StoreError::Decode)?)?;
        let level = write_atomically(&self.store.dir.join(HEAD), &bytes, false)?;
        if Self::read_head(&self.store)? != Some(h) {
            return Err(StoreError::Decode);
        }
        self.head = h;
        Ok(level)
    }
    pub(crate) fn open(store: MemoryStore) -> R<(Self, Option<Backup>)> {
        sys::ensure_dir(&store.dir)?;
        let lock = acquire_write_lock(&store.dir)?;
        store.protector.preflight()?;
        let existing = Self::read_head(&store)?;
        let head = if let Some(h) = existing {
            h
        } else {
            if std::fs::read_dir(&store.dir)
                .map_err(|_| StoreError::Io)?
                .any(|e| e.is_err() || e.unwrap().file_name() != LOCK_FILE)
            {
                return Err(StoreError::Decode);
            }
            Head {
                magic: *b"LYP1",
                store: random_store_id()?,
                reserved: 0,
                generation: 0,
                floor: 0,
                hash: [0; 32],
            }
        };
        let mut disk = Self {
            store,
            _lock: lock,
            head,
        };
        if existing.is_none() {
            disk.write_floor(head)?;
            disk.publish(head)?;
        }
        disk.verify_floor(head)?;
        if head.reserved > 0
            && disk.store.protector.key_required()
            && disk.store.protector.key_binding()?.is_none()
        {
            return Err(StoreError::Protection);
        }
        let binding = disk.store.protector.initialize_key(head.store, 1)?;
        if binding.store_id != head.store || binding.key_generation != 1 {
            return Err(StoreError::Protection);
        }
        let data = if head.generation == 0 {
            if head.floor != 0 || head.reserved != 0 {
                return Err(StoreError::Decode);
            }
            None
        } else {
            Some(disk.read(head)?)
        };
        Ok((disk, data))
    }
    fn read(&self, h: Head) -> R<Backup> {
        let bytes = bounded_read(&self.store.dir.join(h.slot().file_name()), MAX)?
            .ok_or(StoreError::Decode)?;
        if sha(&bytes) != h.hash {
            return Err(StoreError::Decode);
        }
        let mut plain = self.store.protector.open_bound(
            &EnvelopeExpectation {
                store_id: Some(h.store),
                key_generation: Some(1),
                scope: ProtectionScope::Snapshot,
                slot: Some(h.slot()),
            },
            &bytes,
        )?;
        let result = postcard::from_bytes::<Backup>(&plain.payload);
        plain.zeroize_payload();
        let b = result.map_err(|_| StoreError::Decode)?;
        if !plain.authenticated
            || plain.context.commit_generation != h.generation
            || plain.context.nonce_counter > h.reserved
            || b.deletion_watermark.0 != h.floor
            || b.tombstones.watermark != b.deletion_watermark
            || b.profile_id.0 != 0
        {
            return Err(StoreError::Decode);
        }
        Ok(b)
    }
    pub(crate) fn save<G>(
        &mut self,
        b: &Backup,
        purge: bool,
        valid: impl FnOnce() -> Option<G>,
    ) -> R<DurabilityAckLevel> {
        let mut h = self.head;
        if h.reserved >= INVOCATION_BUDGET_LIMIT
            || b.deletion_watermark.0 < h.floor
            || Self::read_head(&self.store)? != Some(h)
        {
            return Err(StoreError::Protection);
        }
        self.verify_floor(h)?;
        let purge = purge || b.deletion_watermark.0 > h.floor;
        h.reserved += 1;
        h.floor = b.deletion_watermark.0;
        // A purge in progress must never fall back to a pre-undo snapshot.
        if purge {
            h.hash = [0; 32];
        }
        let reserve = self.publish(h)?;
        h.generation += 1;
        let floor = if purge { self.write_floor(h)? } else { reserve };
        let mut bytes = postcard::to_stdvec(b).map_err(|_| StoreError::Decode)?;
        let sealed = self.store.protector.seal_bound(
            &EnvelopeContext {
                store_id: h.store,
                key_generation: 1,
                commit_generation: h.generation,
                nonce_counter: h.reserved,
                scope: ProtectionScope::Snapshot,
                slot: Some(h.slot()),
            },
            &bytes,
        );
        zeroize(&mut bytes);
        let sealed = sealed?;
        if sealed.len() > MAX {
            return Err(StoreError::Decode);
        }
        h.hash = sha(&sealed);
        let body = write_atomically(&self.store.dir.join(h.slot().file_name()), &sealed, false)?;
        if self.read(h)? != *b || Self::read_head(&self.store)? != Some(self.head) {
            return Err(StoreError::Protection);
        }
        self.verify_floor(h)?;
        let _authority = valid().ok_or(StoreError::Protection)?;
        let level = self.publish(h)?;
        if purge {
            remove_file_durably(&self.store.dir.join(h.slot().other().file_name()))?;
        }
        Ok(
            if [reserve, floor, body, level]
                .iter()
                .all(|l| l.is_power_loss_verified())
            {
                level
            } else {
                DurabilityAckLevel::ProcessCrashSafe
            },
        )
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn durable_matrix() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("db");
        let open = || {
            #[cfg(windows)]
            let store = MemoryStore::new(&path);
            #[cfg(not(windows))]
            let store = MemoryStore::with_protector(&path, Box::new(test_support::envelope(7)));
            Disk::open(store)
        };
        let mut b = crate::v1_profile::ProfileBridge::isolated_volatile(&Default::default())
            .export_backup();
        let (mut disk, _) = open().unwrap();
        assert!(open().is_err());
        assert!(
            disk.save(&b, false, || Some(()))
                .unwrap()
                .is_process_crash_safe()
        );
        let old_head = std::fs::read(path.join(HEAD)).unwrap();
        let old = std::fs::read(path.join(Slot::A.file_name())).unwrap();
        drop(disk);
        let (mut disk, loaded) = open().unwrap();
        assert_eq!(loaded, Some(b.clone()));
        b.deletion_watermark.0 += 1;
        b.tombstones.watermark = b.deletion_watermark;
        disk.save(&b, true, || Some(())).unwrap();
        drop(disk);
        assert!(!path.join(Slot::A.file_name()).exists());
        std::fs::write(path.join(Slot::A.file_name()), old).unwrap();
        let head = std::fs::read(path.join(HEAD)).unwrap();
        std::fs::write(path.join(HEAD), old_head).unwrap();
        assert!(open().is_err());
        std::fs::write(path.join(HEAD), head).unwrap();
        let (mut disk, loaded) = open().unwrap();
        assert_eq!(loaded, Some(b.clone()));
        assert!(disk.save(&b, false, || None::<()>).is_err());
        drop(disk);
        assert_eq!(open().unwrap().1, Some(b));
        std::fs::write(path.join(Slot::B.file_name()), b"broken").unwrap();
        assert!(open().is_err());
    }
}
