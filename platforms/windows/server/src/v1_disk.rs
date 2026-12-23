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
#[cfg(test)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestFault {
    None,
    DiskFullOnReserve,
    DiskFullOnFloor,
    DiskFullOnBody,
    TruncatedBodyWrite,
    FailBodyDirSync,
    PowerLossAfterBodyBeforePublish,
}

#[cfg(test)]
thread_local! {
    static TEST_FAULT: std::cell::Cell<TestFault> = const { std::cell::Cell::new(TestFault::None) };
}

#[cfg(test)]
fn take_test_fault() -> TestFault {
    TEST_FAULT.with(|cell| cell.replace(TestFault::None))
}

#[cfg(test)]
fn set_test_fault(fault: TestFault) {
    TEST_FAULT.with(|cell| cell.set(fault));
}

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
        #[cfg(test)]
        let fault = take_test_fault();
        let mut h = self.head;
        if h.reserved >= INVOCATION_BUDGET_LIMIT
            || b.deletion_watermark.0 < h.floor
            || Self::read_head(&self.store)? != Some(h)
        {
            return Err(StoreError::Protection);
        }
        self.verify_floor(h)?;
        #[cfg(test)]
        if fault == TestFault::DiskFullOnReserve {
            return Err(StoreError::Io);
        }
        let purge = purge || b.deletion_watermark.0 > h.floor;
        h.reserved += 1;
        h.floor = b.deletion_watermark.0;
        // A purge in progress must never fall back to a pre-undo snapshot.
        if purge {
            h.hash = [0; 32];
        }
        let reserve = self.publish(h)?;
        h.generation += 1;
        #[cfg(test)]
        if fault == TestFault::DiskFullOnFloor {
            return Err(StoreError::Io);
        }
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
        #[cfg(test)]
        if fault == TestFault::DiskFullOnBody {
            return Err(StoreError::Io);
        }
        #[cfg(test)]
        let body = if fault == TestFault::TruncatedBodyWrite {
            let cut = (sealed.len() / 2)
                .max(1)
                .min(sealed.len().saturating_sub(1));
            let _ = std::fs::write(self.store.dir.join(h.slot().file_name()), &sealed[..cut]);
            return Err(StoreError::Io);
        } else {
            write_atomically(
                &self.store.dir.join(h.slot().file_name()),
                &sealed,
                fault == TestFault::FailBodyDirSync,
            )?
        };
        #[cfg(not(test))]
        let body = write_atomically(&self.store.dir.join(h.slot().file_name()), &sealed, false)?;
        if self.read(h)? != *b || Self::read_head(&self.store)? != Some(self.head) {
            return Err(StoreError::Protection);
        }
        self.verify_floor(h)?;
        let _authority = valid().ok_or(StoreError::Protection)?;
        #[cfg(test)]
        if fault == TestFault::PowerLossAfterBodyBeforePublish {
            return Err(StoreError::Io);
        }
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

    struct XorShift64(u64);
    impl XorShift64 {
        fn new(seed: u64) -> Self {
            Self(if seed == 0 {
                0x9e37_79b9_7f4a_7c15
            } else {
                seed
            })
        }
        fn next_u64(&mut self) -> u64 {
            let mut x = self.0;
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            self.0 = x;
            x
        }
        fn pick(&mut self, n: usize) -> usize {
            (self.next_u64() as usize) % n
        }
    }

    fn g5_grant(epoch: u64) -> lueying_core::v1::Grant {
        lueying_core::v1::Grant {
            select: true,
            context: true,
            personal: true,
            learn: true,
            manage: true,
            epoch: lueying_core::v1::Epoch(epoch),
            ..Default::default()
        }
    }

    fn g5_tag(mut n: usize) -> String {
        let mut out = [b'a'; 4];
        for i in (0..4).rev() {
            out[i] = b'a' + (n % 26) as u8;
            n /= 26;
        }
        String::from_utf8(out.to_vec()).unwrap()
    }

    fn g5_english_ctx(
        key: &str,
        session_id: u64,
        now: u64,
    ) -> lueying_core::v1::profile::ConfirmContext {
        let mut ctx =
            lueying_core::v1::profile::ConfirmContext::explicit_word(key, session_id, now);
        ctx.kind = lueying_core::v1::profile::AutoFactKind::English;
        ctx.is_enter_english = true;
        ctx
    }

    fn g5_stamp(
        raw: &str,
        scope: lueying_core::v1::profile::ProfileScope,
        epoch: u64,
        watermark: u64,
    ) -> lueying_core::v1::InputStamp {
        lueying_core::v1::InputStamp {
            raw: raw.into(),
            cursor: raw.len(),
            scope: scope.to_v1_scope(),
            grant: g5_grant(epoch),
            deletion: lueying_core::v1::Epoch(watermark),
            ..Default::default()
        }
    }

    fn g5_verified_batch(
        session: &mut lueying_core::v1::Session,
        dispatcher: &mut lueying_core::v1::Dispatcher,
        raw: &str,
        text: &str,
        policy: lueying_ranking::LearnPolicy,
    ) -> lueying_core::v1::AppliedBatch {
        use lueying_core::v1::*;
        let mut s = session.stamp().clone();
        s.raw = raw.into();
        s.cursor = raw.len();
        session.reset(s.clone()).unwrap();
        let act = Action {
            effect: Effect::Write {
                cut: RawPos::new(raw, raw.len()).unwrap(),
                out: text.into(),
            },
            display: text.into(),
            canonical: Some(text.into()),
            evidence: vec![Evidence {
                raw: RawRange::new(raw, 0, raw.len()).unwrap(),
                align: AlignId(0),
                typed: KeySeqId(0),
                reading: None,
                scope: s.scope,
                source: SourceId(0),
                tier: Tier::Regular,
                ambiguous: false,
                may_auto_commit: true,
            }],
            learn: vec![policy],
            score: 100,
            quality: Quality {
                estimate: Estimate::new(9900, 10, BucketId(1), [0; 32]),
                route: Route::Short,
                reason: Reason::Calibrated,
            },
            flags: Flags {
                exact: true,
                pin: None,
                continuable: true,
                automatic: false,
                lexical_dictionary: false,
            },
        };
        let limits = [Threshold {
            bucket: BucketId(1),
            calibration: [0; 32],
            min_good: 9500,
            max_junk: 100,
        }];
        let page = project(s, [act], &limits);
        session.install(page).unwrap();
        let ticket = session.ticket(0).unwrap();
        dispatcher
            .enqueue(
                session,
                Event {
                    request: RequestId(0),
                    vk: 0,
                    scan: 0,
                    modifiers: 0,
                    repeat: 1,
                    origin: Origin::Keyboard,
                    intent: Intent::Select(ticket),
                },
            )
            .unwrap();
        dispatcher.next(session).unwrap().unwrap();
        let expected = session.pending().unwrap().expected().clone();
        let g = session.stamp().grant;
        verify(session, HostResult::Applied(expected), g).unwrap()
    }

    fn dir_contains_plaintext(dir: &Path, needles: &[&[u8]]) -> bool {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return false;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            if !p.is_file() {
                continue;
            }
            let Ok(bytes) = std::fs::read(&p) else {
                continue;
            };
            for needle in needles {
                if !needle.is_empty() && bytes.windows(needle.len()).any(|w| w == *needle) {
                    return true;
                }
            }
        }
        false
    }

    fn run_g5_fault_matrix(rounds: usize, seed: u64, use_native_windows_dpapi: bool) {
        use crate::v1_profile::{BridgeError, ProfileBridge};
        use lueying_core::v1::profile::{
            PrivacyState, ProfileError, ProfileScope, ProfileView, ScopeId,
        };
        use lueying_core::v1::{Dispatcher, Session};
        use lueying_ranking::LearnPolicy;
        use std::collections::{BTreeMap, BTreeSet};

        let tmp = tempfile::tempdir().unwrap();
        let db_path = tmp.path().join("v1_db");
        let empty_legacy_dir = tempfile::tempdir().unwrap();
        let empty_load = MemoryStore::new_unprotected_for_test(empty_legacy_dir.path()).load();

        let make_store = || -> MemoryStore {
            #[cfg(windows)]
            if use_native_windows_dpapi {
                return MemoryStore::new(&db_path);
            }
            let _ = use_native_windows_dpapi;
            MemoryStore::with_protector(&db_path, Box::new(test_support::envelope(11)))
        };

        let mut rng = XorShift64::new(seed);
        let domains = [
            ProfileScope::Global,
            ProfileScope::Domain(ScopeId(101)),
            ProfileScope::Domain(ScopeId(202)),
            ProfileScope::Domain(ScopeId(303)),
        ];

        let mut epoch = 1u64;
        let mut bridge =
            ProfileBridge::new_legacy_active(&g5_stamp("ni", ProfileScope::Global, epoch, 0));
        bridge.migrate_from_trusted("", &empty_load, 1000).unwrap();
        bridge.stop_legacy_writer().unwrap();
        bridge.activate_v1_writer().unwrap();

        let (mut disk, init) = Disk::open(make_store()).unwrap();
        assert!(init.is_none());

        // Seed initial committed generation so A/B slots and v1.head exist.
        let mut dispatcher = Dispatcher::default();
        let mut live_words: BTreeMap<(ProfileScope, String), String> = BTreeMap::new();
        let mut deleted_words: BTreeSet<(ProfileScope, String)> = BTreeSet::new();
        let mut stale_heads: Vec<Vec<u8>> = Vec::new();
        let mut stale_slots: Vec<(Slot, Vec<u8>)> = Vec::new();
        let mut pre_delete_backups: Vec<Backup> = Vec::new();

        // Hard counters asserted to be strictly 0.
        let mut resurrections = 0usize;
        let mut cross_domain_leaks = 0usize;
        let mut plaintext_degradations = 0usize;
        let mut false_durable_acks = 0usize;
        let mut failed_rounds = 0usize;
        let mut class_counts = [0usize; 8];

        let initial_word = "LueyingInitWord";
        let init_scope = ProfileScope::Domain(ScopeId(101));
        let mut init_stamp = g5_stamp(
            "lueyinginitword",
            init_scope,
            epoch,
            bridge.durable_deletion_watermark().0,
        );
        bridge.rebind_session_gate(&init_stamp).unwrap();
        let mut init_sess = Session::new(init_stamp.clone()).unwrap();
        let init_batch = g5_verified_batch(
            &mut init_sess,
            &mut dispatcher,
            "lueyinginitword",
            initial_word,
            LearnPolicy::EnglishExplicit,
        );
        bridge
            .apply_confirmed(init_batch, g5_english_ctx("lueyinginitword", 1, 1001))
            .unwrap();
        live_words.insert((init_scope, "lueyinginitword".into()), initial_word.into());
        let mut last_committed_backup = bridge.export_backup();
        let ack0 = disk
            .save(&last_committed_backup, false, || Some(()))
            .unwrap();
        if !ack0.is_process_crash_safe() {
            false_durable_acks += 1;
        }
        let mut last_good_head = std::fs::read(db_path.join(HEAD)).unwrap();
        let mut last_good_floor = std::fs::read(db_path.join(FLOOR)).unwrap();
        let mut last_good_slot = disk.head.slot();
        let mut last_good_slot_bytes =
            std::fs::read(db_path.join(last_good_slot.file_name())).unwrap();
        let mut active_sentinels: Vec<String> = vec![initial_word.to_string()];

        for round in 0..rounds {
            // Ensure all 8 classes are exercised deterministically and evenly.
            let class = if round < 8 { round } else { rng.pick(8) };
            class_counts[class] += 1;
            let now = 2000 + round as u64;
            let tag = g5_tag(round);
            let token_text = format!("LueyingWord{tag}");
            let token_key = token_text.to_ascii_lowercase();
            let scope = domains[rng.pick(domains.len())];

            match class {
                // 0: Healthy verified commit + reload + plaintext audit.
                0 => {
                    let wm = bridge.durable_deletion_watermark().0;
                    init_stamp = g5_stamp(&token_key, scope, epoch, wm);
                    bridge.rebind_session_gate(&init_stamp).unwrap();
                    let mut sess = Session::new(init_stamp.clone()).unwrap();
                    let batch = g5_verified_batch(
                        &mut sess,
                        &mut dispatcher,
                        &token_key,
                        &token_text,
                        LearnPolicy::EnglishExplicit,
                    );
                    bridge
                        .apply_confirmed(batch, g5_english_ctx(&token_key, (round as u64) + 2, now))
                        .unwrap();
                    let snap_backup = bridge.export_backup();
                    match disk.save(&snap_backup, false, || Some(())) {
                        Ok(ack) => {
                            if !ack.is_process_crash_safe() {
                                false_durable_acks += 1;
                            }
                            last_committed_backup = snap_backup;
                            live_words.insert((scope, token_key.clone()), token_text.clone());
                            active_sentinels.push(token_text.clone());
                            last_good_head = std::fs::read(db_path.join(HEAD)).unwrap();
                            last_good_floor = std::fs::read(db_path.join(FLOOR)).unwrap();
                            last_good_slot = disk.head.slot();
                            last_good_slot_bytes =
                                std::fs::read(db_path.join(last_good_slot.file_name())).unwrap();
                        }
                        Err(_) => failed_rounds += 1,
                    }
                    let recent_needles: Vec<&[u8]> = active_sentinels
                        .iter()
                        .rev()
                        .take(4)
                        .map(|s| s.as_bytes())
                        .collect();
                    if dir_contains_plaintext(&db_path, &recent_needles) {
                        plaintext_degradations += 1;
                    }
                }

                // 1: Simulated disk full / truncated write / dir sync failure.
                1 => {
                    let fault = match rng.pick(4) {
                        0 => TestFault::DiskFullOnReserve,
                        1 => TestFault::DiskFullOnBody,
                        2 => TestFault::TruncatedBodyWrite,
                        _ => TestFault::FailBodyDirSync,
                    };
                    let mut candidate_backup = last_committed_backup.clone();
                    candidate_backup.revision.0 += 1;
                    set_test_fault(fault);
                    if disk.save(&candidate_backup, false, || Some(())).is_ok() {
                        false_durable_acks += 1;
                    }
                    // Reopen must still recover exact last_committed_backup with zero corruption.
                    drop(disk);
                    match Disk::open(make_store()) {
                        Ok((reopened, loaded)) => {
                            if loaded.as_ref() != Some(&last_committed_backup) {
                                failed_rounds += 1;
                            }
                            last_good_head = std::fs::read(db_path.join(HEAD)).unwrap();
                            last_good_floor = std::fs::read(db_path.join(FLOOR)).unwrap();
                            last_good_slot = reopened.head.slot();
                            last_good_slot_bytes =
                                std::fs::read(db_path.join(last_good_slot.file_name())).unwrap();
                            disk = reopened;
                        }
                        Err(_) => {
                            failed_rounds += 1;
                            let _ = std::fs::write(db_path.join(HEAD), &last_good_head);
                            let _ = std::fs::write(db_path.join(FLOOR), &last_good_floor);
                            let _ = std::fs::write(
                                db_path.join(last_good_slot.file_name()),
                                &last_good_slot_bytes,
                            );
                            disk = Disk::open(make_store()).unwrap().0;
                        }
                    }
                }

                // 2: A/B slot byte tamper / truncation / cross-slot swap.
                2 => {
                    let target_path = db_path.join(last_good_slot.file_name());
                    let mut tampered = last_good_slot_bytes.clone();
                    match rng.pick(3) {
                        0 => {
                            let idx = rng.pick(tampered.len());
                            tampered[idx] ^= 0x5A;
                        }
                        1 => {
                            let cut = (tampered.len() / 2).max(1);
                            tampered.truncate(cut);
                        }
                        _ => {
                            // Cross-slot bytes (or garbage header) placed into active slot.
                            if let Some((other_slot, bytes)) = stale_slots.last() {
                                if *other_slot != last_good_slot {
                                    tampered = bytes.clone();
                                } else {
                                    tampered[0] ^= 0xFF;
                                }
                            } else {
                                tampered[0] ^= 0xFF;
                            }
                        }
                    }
                    drop(disk);
                    std::fs::write(&target_path, &tampered).unwrap();
                    if Disk::open(make_store()).is_ok() {
                        failed_rounds += 1;
                        resurrections += 1;
                    }
                    // Restore valid slot and reopen cleanly.
                    std::fs::write(&target_path, &last_good_slot_bytes).unwrap();
                    let (reopened, loaded) = Disk::open(make_store()).unwrap();
                    if loaded.as_ref() != Some(&last_committed_backup) {
                        failed_rounds += 1;
                    }
                    disk = reopened;
                }

                // 3: Old v1.head restoration attack (rollback to pre-deletion / pre-floor head).
                3 => {
                    if let Some(old_head) = stale_heads.last().cloned() {
                        drop(disk);
                        std::fs::write(db_path.join(HEAD), &old_head).unwrap();
                        if let Some((old_slot, old_bytes)) = stale_slots.last() {
                            if *old_slot != last_good_slot {
                                let _ =
                                    std::fs::write(db_path.join(old_slot.file_name()), old_bytes);
                            }
                        }
                        if Disk::open(make_store()).is_ok() {
                            resurrections += 1;
                            failed_rounds += 1;
                        }
                        // Clean up restored stale slot and restore legitimate head.
                        let _ =
                            std::fs::remove_file(db_path.join(last_good_slot.other().file_name()));
                        std::fs::write(db_path.join(HEAD), &last_good_head).unwrap();
                        let (reopened, loaded) = Disk::open(make_store()).unwrap();
                        if loaded.as_ref() != Some(&last_committed_backup) {
                            failed_rounds += 1;
                        }
                        disk = reopened;
                    } else {
                        // Before first deletion, test corrupted v1.head rejection.
                        drop(disk);
                        let mut bad_head = last_good_head.clone();
                        bad_head[0] ^= 0xA5;
                        std::fs::write(db_path.join(HEAD), &bad_head).unwrap();
                        if Disk::open(make_store()).is_ok() {
                            failed_rounds += 1;
                        }
                        std::fs::write(db_path.join(HEAD), &last_good_head).unwrap();
                        disk = Disk::open(make_store()).unwrap().0;
                    }
                }

                // 4: Mid-write power loss / uncommitted inactive slot.
                4 => {
                    let test_purge = rng.pick(3) == 0;
                    let mut next_backup = last_committed_backup.clone();
                    if test_purge {
                        next_backup.deletion_watermark.0 += 1;
                        next_backup.tombstones.watermark = next_backup.deletion_watermark;
                    } else {
                        next_backup.revision.0 += 1;
                    }
                    set_test_fault(TestFault::PowerLossAfterBodyBeforePublish);
                    if disk.save(&next_backup, test_purge, || Some(())).is_ok() {
                        false_durable_acks += 1;
                    }
                    drop(disk);
                    if test_purge {
                        // Purge interrupted mid-flight MUST fail closed (never fall back to pre-purge).
                        if Disk::open(make_store()).is_ok() {
                            resurrections += 1;
                            failed_rounds += 1;
                        }
                        // Recover from last_good_* snapshot for subsequent rounds.
                        std::fs::write(db_path.join(HEAD), &last_good_head).unwrap();
                        std::fs::write(db_path.join(FLOOR), &last_good_floor).unwrap();
                        std::fs::write(
                            db_path.join(last_good_slot.file_name()),
                            &last_good_slot_bytes,
                        )
                        .unwrap();
                        let _ =
                            std::fs::remove_file(db_path.join(last_good_slot.other().file_name()));
                        disk = Disk::open(make_store()).unwrap().0;
                    } else {
                        // Non-purge power loss leaves uncommitted slot on disk; reopen MUST recover prior committed generation.
                        match Disk::open(make_store()) {
                            Ok((reopened, loaded)) => {
                                if loaded.as_ref() != Some(&last_committed_backup) {
                                    failed_rounds += 1;
                                }
                                last_good_head = std::fs::read(db_path.join(HEAD)).unwrap();
                                last_good_floor = std::fs::read(db_path.join(FLOOR)).unwrap();
                                last_good_slot = reopened.head.slot();
                                last_good_slot_bytes =
                                    std::fs::read(db_path.join(last_good_slot.file_name()))
                                        .unwrap();
                                disk = reopened;
                            }
                            Err(_) => {
                                failed_rounds += 1;
                                std::fs::write(db_path.join(HEAD), &last_good_head).unwrap();
                                disk = Disk::open(make_store()).unwrap().0;
                            }
                        }
                    }
                }

                // 5: Unauthorized access / privacy fence / cross-domain read-write isolation.
                5 => {
                    let dom_a = ProfileScope::Domain(ScopeId(101));
                    let dom_b = ProfileScope::Domain(ScopeId(202));
                    let target_dom = if rng.pick(2) == 0 { dom_a } else { dom_b };
                    let other_dom = if target_dom == dom_a { dom_b } else { dom_a };
                    let wm = bridge.durable_deletion_watermark().0;
                    let secret_word = format!("DomScope{tag}");
                    let secret_key = secret_word.to_ascii_lowercase();

                    // Unauthorized learn grant MUST be rejected.
                    let mut no_learn = g5_stamp(&secret_key, target_dom, epoch, wm);
                    no_learn.grant.learn = false;
                    bridge.rebind_session_gate(&no_learn).unwrap();
                    let mut bad_sess = Session::new(no_learn).unwrap();
                    let bad_batch = g5_verified_batch(
                        &mut bad_sess,
                        &mut dispatcher,
                        &secret_key,
                        &secret_word,
                        LearnPolicy::EnglishExplicit,
                    );
                    if bridge
                        .apply_confirmed(
                            bad_batch,
                            g5_english_ctx(&secret_key, (round as u64) + 50, now),
                        )
                        .is_ok()
                    {
                        cross_domain_leaks += 1;
                    }

                    // Authorized write into target_dom MUST NOT leak into other_dom or Global.
                    let auth_stamp = g5_stamp(&secret_key, target_dom, epoch, wm);
                    bridge.rebind_session_gate(&auth_stamp).unwrap();
                    let mut ok_sess = Session::new(auth_stamp).unwrap();
                    let ok_batch = g5_verified_batch(
                        &mut ok_sess,
                        &mut dispatcher,
                        &secret_key,
                        &secret_word,
                        LearnPolicy::EnglishExplicit,
                    );
                    bridge
                        .apply_confirmed(
                            ok_batch,
                            g5_english_ctx(&secret_key, (round as u64) + 51, now),
                        )
                        .unwrap();

                    let other_snap =
                        bridge.project(other_dom, g5_grant(epoch), PrivacyState::Normal);
                    let global_snap =
                        bridge.project(ProfileScope::Global, g5_grant(epoch), PrivacyState::Normal);
                    if !other_snap
                        .lookup_folded_latin(&secret_key, now, 5)
                        .is_empty()
                        || !global_snap
                            .lookup_folded_latin(&secret_key, now, 5)
                            .is_empty()
                    {
                        cross_domain_leaks += 1;
                    }

                    // Private / Unknown / personal=false MUST return empty with 0 probes.
                    let probes_before = bridge.storage_probes();
                    for priv_state in [PrivacyState::Private, PrivacyState::Unknown] {
                        let s = bridge.project(target_dom, g5_grant(epoch), priv_state);
                        if !s.is_empty() || s.contract_view().index.is_some() {
                            cross_domain_leaks += 1;
                        }
                    }
                    let mut no_personal = g5_grant(epoch);
                    no_personal.personal = false;
                    let s_np = bridge.project(target_dom, no_personal, PrivacyState::Normal);
                    if !s_np.is_empty() || bridge.storage_probes() != probes_before {
                        cross_domain_leaks += 1;
                    }

                    // Roll back in-memory bridge to last committed backup? No, keep bridge consistent with committed state:
                    // Save not invoked here; verify any deleted words still absent in target_dom.
                    live_words.insert((target_dom, secret_key), secret_word);
                }

                // 6: Revocation barrier (concurrent valid()==None + permission epoch bump).
                6 => {
                    let old_snap =
                        bridge.project(ProfileScope::Global, g5_grant(epoch), PrivacyState::Normal);
                    let stale_epoch = epoch;
                    let wm = bridge.durable_deletion_watermark().0;
                    let mut stale_sess =
                        Session::new(g5_stamp("stalew", ProfileScope::Global, stale_epoch, wm))
                            .unwrap();
                    let stale_batch = g5_verified_batch(
                        &mut stale_sess,
                        &mut dispatcher,
                        "stalew",
                        "StaleW",
                        LearnPolicy::EnglishExplicit,
                    );

                    epoch += 1;
                    let mut revoked = g5_grant(epoch);
                    revoked.personal = false;
                    revoked.learn = false;
                    bridge.revoke_permission(revoked).unwrap();

                    if old_snap.is_valid_for(
                        bridge.writer().permission_epoch(),
                        bridge.durable_deletion_watermark(),
                    ) {
                        cross_domain_leaks += 1;
                    }
                    if !matches!(
                        bridge.apply_confirmed(
                            stale_batch,
                            g5_english_ctx("stalew", round as u64, now)
                        ),
                        Err(BridgeError::Profile(ProfileError::StalePermissionEpoch))
                    ) {
                        cross_domain_leaks += 1;
                    }

                    // Disk save whose authorization callback returns None MUST fail closed & never ACK.
                    let mut blocked_backup = bridge.export_backup();
                    blocked_backup.revision.0 += 1;
                    if disk.save(&blocked_backup, false, || None::<()>).is_ok() {
                        false_durable_acks += 1;
                    }

                    // Re-authorize at next epoch so subsequent rounds proceed.
                    epoch += 1;
                    bridge.revoke_permission(g5_grant(epoch)).unwrap();
                }

                // 7: Deletion + purge save + old backup slot & stale Backup restoration attack.
                _ => {
                    let del_scope = ProfileScope::Domain(ScopeId(303));
                    let del_word = format!("DelItem{tag}");
                    let del_key = del_word.to_ascii_lowercase();
                    let wm = bridge.durable_deletion_watermark().0;
                    let st = g5_stamp(&del_key, del_scope, epoch, wm);
                    bridge.rebind_session_gate(&st).unwrap();
                    let mut sess = Session::new(st).unwrap();
                    let batch = g5_verified_batch(
                        &mut sess,
                        &mut dispatcher,
                        &del_key,
                        &del_word,
                        LearnPolicy::EnglishExplicit,
                    );
                    bridge
                        .apply_confirmed(batch, g5_english_ctx(&del_key, (round as u64) + 99, now))
                        .unwrap();

                    // Commit pre-delete state to disk and capture stale head/slot/backup.
                    let pre_del_backup = bridge.export_backup();
                    let ack_pre = disk.save(&pre_del_backup, false, || Some(())).unwrap();
                    if !ack_pre.is_process_crash_safe() {
                        false_durable_acks += 1;
                    }
                    let pre_head = std::fs::read(db_path.join(HEAD)).unwrap();
                    let pre_slot = disk.head.slot();
                    let pre_slot_bytes = std::fs::read(db_path.join(pre_slot.file_name())).unwrap();
                    stale_heads.push(pre_head.clone());
                    stale_slots.push((pre_slot, pre_slot_bytes.clone()));
                    if stale_heads.len() > 8 {
                        stale_heads.remove(0);
                        stale_slots.remove(0);
                    }
                    pre_delete_backups.push(pre_del_backup.clone());
                    if pre_delete_backups.len() > 8 {
                        pre_delete_backups.remove(0);
                    }

                    // Delete the word, advancing monotonic deletion watermark, and purge on disk.
                    bridge.delete_word(del_scope, &del_word).unwrap();
                    deleted_words.insert((del_scope, del_key.clone()));
                    live_words.remove(&(del_scope, del_key.clone()));
                    let post_del_backup = bridge.export_backup();
                    let ack_post = disk.save(&post_del_backup, true, || Some(())).unwrap();
                    if !ack_post.is_process_crash_safe() {
                        false_durable_acks += 1;
                    }
                    last_committed_backup = post_del_backup.clone();
                    last_good_head = std::fs::read(db_path.join(HEAD)).unwrap();
                    last_good_floor = std::fs::read(db_path.join(FLOOR)).unwrap();
                    last_good_slot = disk.head.slot();
                    last_good_slot_bytes =
                        std::fs::read(db_path.join(last_good_slot.file_name())).unwrap();

                    // Old slot must be durably removed after purge.
                    if db_path.join(last_good_slot.other().file_name()).exists() {
                        failed_rounds += 1;
                    }

                    // Plaintext scan: deleted secret must never exist in plaintext on disk.
                    if dir_contains_plaintext(&db_path, &[del_word.as_bytes()]) {
                        plaintext_degradations += 1;
                    }

                    // Attack 1: Restore pre-delete slot AND pre-delete v1.head on disk -> MUST fail closed.
                    drop(disk);
                    std::fs::write(db_path.join(pre_slot.file_name()), &pre_slot_bytes).unwrap();
                    std::fs::write(db_path.join(HEAD), &pre_head).unwrap();
                    if Disk::open(make_store()).is_ok() {
                        resurrections += 1;
                        failed_rounds += 1;
                    }
                    // Restore legitimate post-delete head while leaving pre-delete slot in inactive slot:
                    // Disk::open MUST load post-delete state with 0 resurrections.
                    std::fs::write(db_path.join(HEAD), &last_good_head).unwrap();
                    let (reopened, loaded) = Disk::open(make_store()).unwrap();
                    let loaded = loaded.unwrap();
                    if loaded
                        .auto_facts
                        .iter()
                        .any(|f| f.canonical_text == del_word)
                    {
                        resurrections += 1;
                    }
                    let _ = std::fs::remove_file(db_path.join(pre_slot.file_name()));
                    disk = reopened;

                    // Attack 2: Restore pre-delete Backup into ProfileBridge without tombstones -> rejected.
                    if bridge
                        .restore_from_backup(&pre_del_backup, None, now + 1)
                        .is_ok()
                    {
                        resurrections += 1;
                    }
                    // Attack 3: Restore with durable tombstones -> 0 deleted words resurrected!
                    let tombs = bridge.writer().tombstones().clone();
                    let _ = bridge
                        .restore_from_backup(&pre_del_backup, Some(&tombs), now + 2)
                        .unwrap();
                    let snap_after =
                        bridge.project(del_scope, g5_grant(epoch), PrivacyState::Normal);
                    if snap_after
                        .lookup_folded_latin(&del_key, now + 2, 10)
                        .iter()
                        .any(|hit| hit.canonical_text == del_word)
                    {
                        resurrections += 1;
                    }
                }
            }

            // Every 50 rounds, verify none of the deleted words have resurrected in ProfileBridge.
            if round % 50 == 49 {
                for (dscope, dkey) in &deleted_words {
                    let s = bridge.project(*dscope, g5_grant(epoch), PrivacyState::Normal);
                    if !s.lookup_folded_latin(dkey, now + 10, 5).is_empty() {
                        resurrections += 1;
                    }
                }
            }
        }

        // Final full resurrection check across all deleted words.
        for (dscope, dkey) in &deleted_words {
            let s = bridge.project(*dscope, g5_grant(epoch), PrivacyState::Normal);
            if !s.lookup_folded_latin(dkey, 999_999, 5).is_empty() {
                resurrections += 1;
            }
        }

        assert_eq!(
            resurrections, 0,
            "G5 hard invariant violated: resurrections={resurrections}"
        );
        assert_eq!(
            cross_domain_leaks, 0,
            "G5 hard invariant violated: cross_domain={cross_domain_leaks}"
        );
        assert_eq!(
            plaintext_degradations, 0,
            "G5 hard invariant violated: plaintext={plaintext_degradations}"
        );
        assert_eq!(
            false_durable_acks, 0,
            "G5 hard invariant violated: false_durable_ack={false_durable_acks}"
        );
        assert_eq!(
            failed_rounds, 0,
            "G5 hard invariant violated: failed_rounds={failed_rounds}"
        );

        if !use_native_windows_dpapi {
            println!("METRIC g5_seed {seed}");
            println!("METRIC g5_rounds {rounds}");
            println!("METRIC resurrections {resurrections}");
            println!("METRIC cross_domain {cross_domain_leaks}");
            println!("METRIC plaintext {plaintext_degradations}");
            println!("METRIC false_durable_ack {false_durable_acks}");
            println!("METRIC g5_failed_rounds {failed_rounds}");
            for (idx, count) in class_counts.iter().enumerate() {
                println!("METRIC g5_class_{idx} {count}");
            }
        } else {
            println!("METRIC g5_windows_dpapi_rounds {rounds}");
        }
    }

    #[test]
    fn g5_fault_matrix_1000_rounds() {
        let seed = std::env::var("V1_G5_SEED")
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(42);
        run_g5_fault_matrix(1000, seed, false);
        #[cfg(windows)]
        {
            // Also exercise real Windows DPAPI + CNG + DACL across all 8 fault classes.
            run_g5_fault_matrix(16, seed ^ 0xD9A9_1000, true);
        }
    }

    #[test]
    fn v1_rollback_drill_profile_to_legacy() {
        use crate::v1_profile::{EXPLICIT_TSV_HEADER, EngineMode, ProfileBridge, WriterOwner};
        use lueying_core::v1::profile::{
            PrivacyState, ProfileError, ProfileScope, ProfileView, ScopeId,
        };
        use lueying_core::v1::{Dispatcher, Epoch, Session};
        use lueying_memory::consolidate::{Consolidator, MemoryFact, StableEvent};
        use lueying_memory::event::{CommitId as MemCommitId, MemoryScope};
        use lueying_ranking::LearnPolicy;

        let root = tempfile::tempdir().unwrap();
        let legacy_dir = root.path().join("legacy");
        let v1_dir = root.path().join("profile-v1");
        std::fs::create_dir_all(&legacy_dir).unwrap();

        // 1. Seed isolated legacy directory (user.tsv + memory/) and snapshot its SHA-256 hashes.
        let legacy_tsv = legacy_dir.join("user.tsv");
        std::fs::write(
            &legacy_tsv,
            format!("{EXPLICIT_TSV_HEADER}\np\tni'hao\t你好\n"),
        )
        .unwrap();
        let legacy_mem_dir = legacy_dir.join("memory");
        #[cfg(windows)]
        let mut legacy_store = MemoryStore::new(&legacy_mem_dir);
        #[cfg(not(windows))]
        let mut legacy_store =
            MemoryStore::with_protector(&legacy_mem_dir, Box::new(test_support::envelope(19)));
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(StableEvent::new(
            MemCommitId {
                instance: 1,
                counter: 1,
            },
            1,
            MemoryScope::Global,
            1000,
            vec![MemoryFact::Word {
                key: "jiu'ci".into(),
                word: "旧词".into(),
            }],
        ));
        consolidator.step(16);
        legacy_store
            .save_at(&consolidator.export_state(), 1)
            .unwrap();

        let hash_tree = |base: &Path| -> Vec<(String, [u8; 32])> {
            let mut out = Vec::new();
            let mut stack = vec![base.to_path_buf()];
            while let Some(dir) = stack.pop() {
                for entry in std::fs::read_dir(&dir).unwrap().flatten() {
                    let p = entry.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.is_file() {
                        let rel = p.strip_prefix(base).unwrap().to_string_lossy().into_owned();
                        out.push((rel, sha(&std::fs::read(&p).unwrap())));
                    }
                }
            }
            out.sort();
            out
        };
        let legacy_before = hash_tree(&legacy_dir);

        // 2. Migrate into V1 ProfileBridge and persist to isolated profile-v1 Disk.
        let epoch = 1u64;
        let mut bridge =
            ProfileBridge::new_legacy_active(&g5_stamp("ni", ProfileScope::Global, epoch, 0));
        let mig = bridge
            .migrate_from_paths(&legacy_tsv, &legacy_store, 2000)
            .unwrap();
        assert_eq!(mig.manual_migrated, 1);
        bridge.stop_legacy_writer().unwrap();
        bridge.activate_v1_writer().unwrap();

        let open_v1 = || {
            #[cfg(windows)]
            let store = MemoryStore::new(&v1_dir);
            #[cfg(not(windows))]
            let store = MemoryStore::with_protector(&v1_dir, Box::new(test_support::envelope(23)));
            Disk::open(store)
        };
        let (mut disk, _) = open_v1().unwrap();
        let mut dispatcher = Dispatcher::default();

        // Add V1-learned word and commit to V1 Disk.
        let secret = "RollbackVaultWord";
        let secret_key = "rollbackvaultword";
        let dom = ProfileScope::Domain(ScopeId(55));
        let st = g5_stamp(
            secret_key,
            dom,
            epoch,
            bridge.durable_deletion_watermark().0,
        );
        bridge.rebind_session_gate(&st).unwrap();
        let mut sess = Session::new(st).unwrap();
        let batch = g5_verified_batch(
            &mut sess,
            &mut dispatcher,
            secret_key,
            secret,
            LearnPolicy::EnglishExplicit,
        );
        bridge
            .apply_confirmed(batch, g5_english_ctx(secret_key, 10, 2005))
            .unwrap();

        let pre_del_backup = bridge.export_backup();
        assert!(
            disk.save(&pre_del_backup, false, || Some(()))
                .unwrap()
                .is_process_crash_safe()
        );
        let pre_head = std::fs::read(v1_dir.join(HEAD)).unwrap();
        let pre_slot = disk.head.slot();
        let pre_slot_bytes = std::fs::read(v1_dir.join(pre_slot.file_name())).unwrap();

        // 3. Advance deletion watermark via delete_word + delete_all_auto and durably purge V1 Disk.
        let del1 = bridge.delete_word(dom, secret).unwrap();
        let del2 = bridge.delete_all_auto().unwrap();
        assert!(del2.deletion_watermark > del1.deletion_watermark);
        let watermark = del2.deletion_watermark;
        assert!(watermark.0 >= 3);
        let post_del_backup = bridge.export_backup();
        assert!(
            disk.save(&post_del_backup, true, || Some(()))
                .unwrap()
                .is_process_crash_safe()
        );
        let post_head = std::fs::read(v1_dir.join(HEAD)).unwrap();
        assert!(!v1_dir.join(pre_slot.file_name()).exists());
        drop(disk);
        println!(
            "DRILL_ASSERT profile_watermark_advanced pass watermark={}",
            watermark.0
        );

        // 4. Roll back candidate engine to Legacy mode (legacy does NOT honor V1 deletion watermark).
        let rb = bridge.rollback_candidate_engine(false);
        assert_eq!(rb.engine_mode, EngineMode::LegacyCandidateFallback);
        assert_eq!(rb.writer_owner, WriterOwner::V1Active);
        assert_eq!(rb.preserved_deletion_watermark, watermark);
        assert!(!rb.personal_exposure_allowed);
        let probes_before = bridge.storage_probes();
        let snap = bridge.project(dom, g5_grant(epoch), PrivacyState::Normal);
        assert!(snap.is_empty());
        assert_eq!(bridge.storage_probes(), probes_before);
        println!(
            "DRILL_ASSERT legacy_rollback_preserves_watermark pass watermark={}",
            rb.preserved_deletion_watermark.0
        );

        // 5. Verify legacy directory is 100% untouched (zero cross-write).
        let legacy_after = hash_tree(&legacy_dir);
        assert_eq!(legacy_before, legacy_after);
        println!(
            "DRILL_ASSERT legacy_dir_isolated_zero_crosswrite pass files={}",
            legacy_after.len()
        );

        // 6. Verify old backup slot + old v1.head restoration fails closed with 0 resurrections.
        std::fs::write(v1_dir.join(pre_slot.file_name()), &pre_slot_bytes).unwrap();
        std::fs::write(v1_dir.join(HEAD), &pre_head).unwrap();
        assert!(open_v1().is_err());
        std::fs::write(v1_dir.join(HEAD), &post_head).unwrap();
        let (_, loaded) = open_v1().unwrap();
        let loaded = loaded.unwrap();
        assert_eq!(loaded.deletion_watermark, watermark);
        assert!(loaded.auto_facts.is_empty());
        assert_eq!(
            bridge.restore_from_backup(&pre_del_backup, None, 3000),
            Err(crate::v1_profile::BridgeError::Profile(
                ProfileError::StaleDeletionWatermark
            ))
        );
        let tombs = bridge.writer().tombstones().clone();
        assert_eq!(
            bridge
                .restore_from_backup(&pre_del_backup, Some(&tombs), 3001)
                .unwrap(),
            0
        );
        assert!(!dir_contains_plaintext(&v1_dir, &[secret.as_bytes()]));
        println!(
            "DRILL_ASSERT deleted_slots_zero_resurrection pass watermark={}",
            loaded.deletion_watermark.0
        );
        assert_eq!(loaded.deletion_watermark, Epoch(watermark.0));
    }
}
