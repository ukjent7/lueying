//! Stage 4 server bridge: migration projector from legacy `user_store` + `memory_store`
//! to V1 [`ProfileWriter`] / [`ProfileSnapshot`], single-writer handoff, and rollback safety
//! (SPEC-V1 §8 & §10 Stage 4).
//!
//! Invariants enforced here:
//! * Translates legacy manual TSV (`#lueying-user-tsv\tv2\tsource=explicit`) and trusted
//!   [`MemoryStore`] snapshots into **stable canonical text + canonical reading / folded Latin
//!   + opaque `ScopeId`** keys. Internal dictionary/package token IDs are strictly forbidden.
//! * Untranslatable automatic contributions (e.g. `Transition`, keyless `Constructed`/`Mixed`,
//!   overlong sentences, session-only facts, sensitive facts, or token-ID entries) are
//!   explicitly **quarantined** rather than silently corrupting or dropping manual records.
//! * Manual record discrepancies or corrupt manual files **block** migration fail-closed.
//! * Single-writer handoff: V1 writer rejects confirmed events until the legacy writer is
//!   explicitly stopped and migration succeeds. No dual-writing is possible.
//! * Rolling back the candidate engine NEVER rolls back `deletion_watermark` and NEVER
//!   re-opens a legacy writer that does not honor deletion watermarks.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use lueying_core::v1::profile::{
    AutoFact, AutoFactKind, ConfirmContext, DeletionReceipt, DeletionTombstones,
    DurableProfileBackup, FactId, LanguageTag, MAX_PHRASE_VISIBLE_CHARS, ManualKind, ManualRecord,
    PrivacyState, ProfileError, ProfileScope, ProfileSnapshot, ProfileStateKind, ProfileWriter,
    RevocationReceipt, RevokeReport, ScopeId, ScoringParams, SourceOrigin, fold_latin_key,
    looks_like_internal_token_id, normalize_reading_key, validate_canonical_text,
};
use lueying_core::v1::{AppliedBatch, CommitId, Epoch, Grant, InputStamp, Revision, visible};
use lueying_memory::consolidate::{ConsolidatorState, FactKey, MemoryFact, is_sensitive};
use lueying_memory::event::MemoryScope;

use crate::memory_store::{DegradedReason, LoadReport, MemoryStore};

/// Exact v2 explicit manual header written by `user_store.rs`.
pub const EXPLICIT_TSV_HEADER: &str = "#lueying-user-tsv\tv2\tsource=explicit";

/// Reason an automatic fact from legacy storage was quarantined instead of imported.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum QuarantineReason {
    MissingCanonicalReading,
    UnsupportedAutoFactKind,
    ExceedsPhraseLimit,
    SessionScopedNotDurable,
    UnassignedDomainScope,
    InternalTokenId,
    SensitiveContent,
    InvalidKeyOrText,
    Tombstoned,
}

/// Diagnostic record for a quarantined untranslatable automatic contribution (zero raw PII
/// required by callers; records reason + scope + stable kind).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct QuarantinedAutoItem {
    pub reason: QuarantineReason,
    pub scope: MemoryScope,
    pub legacy_kind: &'static str,
}

/// Errors emitted by migration or bridge handoff/write operations.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeError {
    Io(String),
    LegacyManualHeaderless { records: usize },
    CorruptManualStore { line: usize, detail: &'static str },
    ManualDiffBlocked { expected: usize, migrated: usize },
    UntrustedMemoryStore(Option<DegradedReason>),
    LegacyWriterStillActive,
    MigrationNotCompleted,
    Quarantined,
    Profile(ProfileError),
}

impl From<ProfileError> for BridgeError {
    fn from(value: ProfileError) -> Self {
        Self::Profile(value)
    }
}

/// Summary of a migration pass from `user_store` TSV + `memory_store` snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MigrationReport {
    pub manual_expected: usize,
    pub manual_migrated: usize,
    pub auto_translated: usize,
    pub auto_quarantined: usize,
    pub auto_tombstoned_skipped: usize,
    pub auxiliary_tsv_lines: usize,
    pub deletion_watermark: Epoch,
    pub quarantine_breakdown: BTreeMap<QuarantineReason, usize>,
}

/// Single-writer ownership state machine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WriterOwner {
    /// Legacy writer is still active; V1 writer MUST reject all writes.
    LegacyActive,
    /// Legacy writer has been stopped & drained; ready for V1 handoff.
    LegacyStopped,
    /// V1 writer is the sole active writer.
    V1Active,
    /// Fail-closed quarantine (untrusted store or unrecoverable watermark violation).
    Quarantined,
    /// Personal profile explicitly disabled.
    Disabled,
}

/// Active candidate engine mode (decoupled from personal deletion watermark).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineMode {
    V1Candidate,
    LegacyCandidateFallback,
}

/// Receipt returned when rolling back the candidate engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RollbackReceipt {
    pub engine_mode: EngineMode,
    pub writer_owner: WriterOwner,
    pub preserved_deletion_watermark: Epoch,
    pub personal_exposure_allowed: bool,
}

/// Parsed explicit manual TSV records ready for migration verification.
#[derive(Clone, Debug)]
pub struct ParsedManualStore {
    pub records: Vec<ManualRecord>,
    pub auxiliary_lines: usize,
}

/// Parse an explicit `user_store` TSV payload strictly.
///
/// * Missing `#lueying-user-tsv\tv2\tsource=explicit` header -> `LegacyManualHeaderless`
///   (never silently mixed into manual!).
/// * Any malformed manual line (`p`, `w`, `r`, `e`, `d`) or internal token ID ->
///   `CorruptManualStore` (blocks migration instead of silently dropping manual entries!).
pub fn parse_explicit_manual_tsv(text: &str) -> Result<ParsedManualStore, BridgeError> {
    let mut lines = text.lines();
    let Some(first) = lines.next() else {
        return Ok(ParsedManualStore {
            records: Vec::new(),
            auxiliary_lines: 0,
        });
    };
    if first != EXPLICIT_TSV_HEADER {
        let non_empty = text
            .lines()
            .filter(|l| {
                let t = l.trim();
                !t.is_empty() && !t.starts_with('#')
            })
            .count();
        return Err(BridgeError::LegacyManualHeaderless { records: non_empty });
    }

    let mut records = Vec::new();
    let mut auxiliary_lines = 0usize;
    let mut next_pin_order = 0u32;
    let mut stable_order = 1u64;

    for (idx, raw_line) in lines.enumerate() {
        let line_no = idx + 2;
        let line = raw_line.trim_end_matches('\r');
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let cols: Vec<&str> = line.split('\t').collect();
        let tag = cols[0];
        match tag {
            "p" => {
                if cols.len() < 3 {
                    return Err(BridgeError::CorruptManualStore {
                        line: line_no,
                        detail: "pin record requires key and text",
                    });
                }
                let key = normalize_reading_key(cols[1])
                    .or_else(|_| fold_latin_key(cols[1]))
                    .map_err(|_| BridgeError::CorruptManualStore {
                        line: line_no,
                        detail: "invalid pin canonical key",
                    })?;
                validate_canonical_text(cols[2]).map_err(|_| BridgeError::CorruptManualStore {
                    line: line_no,
                    detail: "invalid pin canonical text",
                })?;
                let scope = parse_optional_scope(cols.get(3).copied(), line_no)?;
                records.push(ManualRecord {
                    canonical_key: key,
                    canonical_text: cols[2].to_owned(),
                    language: detect_language(cols[2]),
                    layout: None,
                    scope,
                    kind: ManualKind::Pin {
                        order: next_pin_order,
                    },
                    stable_order,
                    deletion_epoch: Epoch(1),
                });
                next_pin_order = next_pin_order.saturating_add(1);
                stable_order += 1;
            }
            "w" => {
                // w <key> <word> <uses> <stability> <last> <miss>
                if cols.len() < 7
                    || cols[3].parse::<u32>().is_err()
                    || cols[4].parse::<f64>().is_err()
                    || cols[5].parse::<u64>().is_err()
                    || cols[6].parse::<u64>().is_err()
                {
                    return Err(BridgeError::CorruptManualStore {
                        line: line_no,
                        detail: "malformed w manual record",
                    });
                }
                let key = normalize_reading_key(cols[1]).map_err(|_| {
                    BridgeError::CorruptManualStore {
                        line: line_no,
                        detail: "invalid w canonical reading key",
                    }
                })?;
                validate_canonical_text(cols[2]).map_err(|_| BridgeError::CorruptManualStore {
                    line: line_no,
                    detail: "invalid w canonical text",
                })?;
                let scope = parse_optional_scope(cols.get(7).copied(), line_no)?;
                records.push(ManualRecord {
                    canonical_key: key,
                    canonical_text: cols[2].to_owned(),
                    language: LanguageTag::Chinese,
                    layout: None,
                    scope,
                    kind: ManualKind::Phrase,
                    stable_order,
                    deletion_epoch: Epoch(1),
                });
                stable_order += 1;
            }
            "r" => {
                // r <typed> <word> <uses> <stability> <last>
                if cols.len() < 6
                    || cols[3].parse::<u32>().is_err()
                    || cols[4].parse::<f64>().is_err()
                    || cols[5].parse::<u64>().is_err()
                {
                    return Err(BridgeError::CorruptManualStore {
                        line: line_no,
                        detail: "malformed r manual binding record",
                    });
                }
                let key = normalize_reading_key(cols[1])
                    .or_else(|_| fold_latin_key(cols[1]))
                    .map_err(|_| BridgeError::CorruptManualStore {
                        line: line_no,
                        detail: "invalid r canonical key",
                    })?;
                validate_canonical_text(cols[2]).map_err(|_| BridgeError::CorruptManualStore {
                    line: line_no,
                    detail: "invalid r canonical text",
                })?;
                let scope = parse_optional_scope(cols.get(6).copied(), line_no)?;
                records.push(ManualRecord {
                    canonical_key: key,
                    canonical_text: cols[2].to_owned(),
                    language: detect_language(cols[2]),
                    layout: None,
                    scope,
                    kind: ManualKind::Binding,
                    stable_order,
                    deletion_epoch: Epoch(1),
                });
                stable_order += 1;
            }
            "e" => {
                // e <lower_key> <word> <uses> <confirms> <last>
                if cols.len() < 6
                    || cols[3].parse::<u32>().is_err()
                    || cols[4].parse::<u32>().is_err()
                    || cols[5].parse::<u64>().is_err()
                {
                    return Err(BridgeError::CorruptManualStore {
                        line: line_no,
                        detail: "malformed e manual english record",
                    });
                }
                let key = fold_latin_key(cols[1]).map_err(|_| BridgeError::CorruptManualStore {
                    line: line_no,
                    detail: "invalid e folded latin key",
                })?;
                validate_canonical_text(cols[2]).map_err(|_| BridgeError::CorruptManualStore {
                    line: line_no,
                    detail: "invalid e surface text",
                })?;
                let scope = parse_optional_scope(cols.get(6).copied(), line_no)?;
                records.push(ManualRecord {
                    canonical_key: key,
                    canonical_text: cols[2].to_owned(),
                    language: LanguageTag::English,
                    layout: None,
                    scope,
                    kind: ManualKind::Phrase,
                    stable_order,
                    deletion_epoch: Epoch(1),
                });
                stable_order += 1;
            }
            "d" => {
                // d <key> <word> <strength> [scope]
                if cols.len() < 4 {
                    return Err(BridgeError::CorruptManualStore {
                        line: line_no,
                        detail: "malformed d manual demote record",
                    });
                }
                let strength =
                    cols[3]
                        .parse::<u16>()
                        .map_err(|_| BridgeError::CorruptManualStore {
                            line: line_no,
                            detail: "invalid d demote strength",
                        })?;
                let key = normalize_reading_key(cols[1])
                    .or_else(|_| fold_latin_key(cols[1]))
                    .map_err(|_| BridgeError::CorruptManualStore {
                        line: line_no,
                        detail: "invalid d canonical key",
                    })?;
                validate_canonical_text(cols[2]).map_err(|_| BridgeError::CorruptManualStore {
                    line: line_no,
                    detail: "invalid d canonical text",
                })?;
                let scope = parse_optional_scope(cols.get(4).copied(), line_no)?;
                records.push(ManualRecord {
                    canonical_key: key,
                    canonical_text: cols[2].to_owned(),
                    language: detect_language(cols[2]),
                    layout: None,
                    scope,
                    kind: ManualKind::Demote { strength },
                    stable_order,
                    deletion_epoch: Epoch(1),
                });
                stable_order += 1;
            }
            "x" | "f" | "t" | "g" | "a" => {
                // Auxiliary/legacy non-lexeme records in user.tsv; counted explicitly.
                auxiliary_lines += 1;
            }
            _ => {
                return Err(BridgeError::CorruptManualStore {
                    line: line_no,
                    detail: "unknown record tag in explicit manual TSV",
                });
            }
        }
    }

    Ok(ParsedManualStore {
        records,
        auxiliary_lines,
    })
}

/// Read an explicit `user_store` TSV file from disk; `NotFound` yields empty manual store.
pub fn read_explicit_manual_file(path: &Path) -> Result<ParsedManualStore, BridgeError> {
    match std::fs::read_to_string(path) {
        Ok(text) => parse_explicit_manual_tsv(&text),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(ParsedManualStore {
            records: Vec::new(),
            auxiliary_lines: 0,
        }),
        Err(err) => Err(BridgeError::Io(err.to_string())),
    }
}

fn parse_optional_scope(raw: Option<&str>, line_no: usize) -> Result<ProfileScope, BridgeError> {
    let Some(s) = raw else {
        return Ok(ProfileScope::Global);
    };
    if s.is_empty() || s == "global" || s == "0" {
        return Ok(ProfileScope::Global);
    }
    let id = s
        .strip_prefix("domain:")
        .unwrap_or(s)
        .parse::<u64>()
        .map_err(|_| BridgeError::CorruptManualStore {
            line: line_no,
            detail: "invalid scope id",
        })?;
    Ok(if id == 0 {
        ProfileScope::Global
    } else {
        ProfileScope::Domain(ScopeId(id))
    })
}

fn detect_language(text: &str) -> LanguageTag {
    if text.is_ascii() && text.bytes().any(|b| b.is_ascii_alphabetic()) {
        LanguageTag::English
    } else if text.chars().any(|c| c.is_ascii_alphabetic()) {
        LanguageTag::Mixed
    } else {
        LanguageTag::Chinese
    }
}

/// Translate legacy `lueying_memory::consolidate::Tombstones` + `included_deletion_epoch`
/// into V1 `DeletionTombstones`.
pub fn translate_legacy_tombstones(
    state: &ConsolidatorState,
    included_deletion_epoch: u64,
) -> DeletionTombstones {
    let mut out = DeletionTombstones::default();
    let mut max_watermark = included_deletion_epoch.max(state.tombstones.clear_epoch());

    for &cid in state.tombstones.revoked_commits() {
        // Stable deterministic mapping of (instance, counter) -> CommitId.
        out.revoked_commits.insert(CommitId(
            cid.instance.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ cid.counter,
        ));
    }
    for (&scope, words) in state.tombstones.deleted_words() {
        let Some(pscope) = ProfileScope::from_memory_scope(scope) else {
            continue;
        };
        for (word, &wm) in words {
            let eff = wm.max(1);
            max_watermark = max_watermark.max(eff);
            out.deleted_words.insert((pscope, word.clone()), Epoch(eff));
        }
    }
    for (&scope, &wm) in state.tombstones.deleted_scopes() {
        let Some(pscope) = ProfileScope::from_memory_scope(scope) else {
            continue;
        };
        let eff = wm.max(1);
        max_watermark = max_watermark.max(eff);
        out.deleted_scopes.insert(pscope, Epoch(eff));
    }
    out.clear_watermark = Epoch(state.tombstones.clear_epoch());
    out.watermark = Epoch(max_watermark);
    out
}

/// Translate a single legacy [`MemoryFact`] into a stable-keyed V1 [`AutoFact`], or return a
/// [`QuarantineReason`] when the fact cannot be cleanly translated without guessing.
fn translate_legacy_fact(
    scope: MemoryScope,
    fact: &MemoryFact,
    session: u64,
    at_secs: u64,
    event_epoch: u64,
    source_hash: u64,
) -> Result<AutoFact, QuarantineReason> {
    let pscope = match scope {
        MemoryScope::Global => ProfileScope::Global,
        MemoryScope::Domain(id) if id.is_assigned() => ProfileScope::Domain(id),
        MemoryScope::Domain(_) => return Err(QuarantineReason::UnassignedDomainScope),
        MemoryScope::Session(_) => return Err(QuarantineReason::SessionScopedNotDurable),
    };

    let (kind, raw_key, raw_text): (AutoFactKind, String, String) = match fact {
        MemoryFact::Word { key, word } => (AutoFactKind::Word, key.clone(), word.clone()),
        MemoryFact::Correction { key, word } => (AutoFactKind::Word, key.clone(), word.clone()),
        MemoryFact::Raw { typed, word } => (AutoFactKind::Alias, typed.clone(), word.clone()),
        MemoryFact::English { word } => (
            AutoFactKind::English,
            word.to_ascii_lowercase(),
            word.clone(),
        ),
        MemoryFact::Sentence { key, text } => {
            if visible(text) > MAX_PHRASE_VISIBLE_CHARS {
                return Err(QuarantineReason::ExceedsPhraseLimit);
            }
            (AutoFactKind::Phrase, key.clone(), text.clone())
        }
        MemoryFact::Constructed { .. } | MemoryFact::Mixed { .. } => {
            return Err(QuarantineReason::MissingCanonicalReading);
        }
        MemoryFact::Transition { .. } => {
            // SPEC §8: "首版仅启词级自动学习"
            return Err(QuarantineReason::UnsupportedAutoFactKind);
        }
    };

    if looks_like_internal_token_id(&raw_key) || looks_like_internal_token_id(&raw_text) {
        return Err(QuarantineReason::InternalTokenId);
    }
    if is_sensitive(&raw_key) || is_sensitive(&raw_text) {
        return Err(QuarantineReason::SensitiveContent);
    }
    if validate_canonical_text(&raw_text).is_err() {
        return Err(QuarantineReason::InvalidKeyOrText);
    }
    let canonical_key = match kind {
        AutoFactKind::English => fold_latin_key(&raw_key),
        _ => normalize_reading_key(&raw_key),
    }
    .map_err(|err| match err {
        ProfileError::InternalTokenIdForbidden => QuarantineReason::InternalTokenId,
        _ => QuarantineReason::InvalidKeyOrText,
    })?;

    let id = FactId::stable(pscope, kind, &canonical_key, &raw_text, None);
    let mut sessions = BTreeSet::new();
    sessions.insert(session);

    Ok(AutoFact {
        id,
        canonical_key,
        canonical_text: raw_text,
        kind,
        scope: pscope,
        optional_prev: None,
        folded_evidence: 1.0,
        folded_time_secs: at_secs,
        folded_sessions: sessions.clone(),
        recent_evidence: Vec::new(),
        count: 1,
        last_bucket: at_secs / 3_600,
        sessions,
        explicit_reselect: kind != AutoFactKind::Phrase,
        source_origin: SourceOrigin::StableHash(source_hash),
        deletion_epoch: Epoch(event_epoch),
        promoted: kind != AutoFactKind::Phrase,
    })
}

/// Server-side Stage 4 Personal Profile Bridge managing migration, single-writer handoff,
/// durable deletion watermark preservation, and candidate engine rollback safety.
pub struct ProfileBridge {
    owner: WriterOwner,
    engine_mode: EngineMode,
    writer: ProfileWriter,
    durable_watermark: Epoch,
    personal_exposure_allowed: bool,
    migration_report: Option<MigrationReport>,
    quarantined_auto: Vec<QuarantinedAutoItem>,
}

impl ProfileBridge {
    /// Fresh instance-local store. Never opens or imports the durable Legacy profile.
    pub(crate) fn isolated_volatile(stamp: &InputStamp) -> Self {
        let mut bridge = Self::new_legacy_active(stamp);
        bridge.writer.set_state_kind(ProfileStateKind::Volatile);
        bridge.owner = WriterOwner::V1Active;
        bridge
    }

    /// A session projection is reconstructed only from an authenticated snapshot.
    pub(crate) fn projection(stamp: &InputStamp, kind: ProfileStateKind) -> Self {
        let mut bridge = Self::isolated_volatile(stamp);
        bridge.writer.set_state_kind(kind);
        bridge
    }
    /// Create a new bridge while the legacy writer is still active.
    pub fn new_legacy_active(stamp: &InputStamp) -> Self {
        Self::with_scoring(stamp, ScoringParams::default())
    }

    pub fn with_scoring(stamp: &InputStamp, scoring: ScoringParams) -> Self {
        let writer = ProfileWriter::with_params(stamp, scoring, ProfileStateKind::Ready);
        let durable_watermark = writer.deletion_watermark();
        Self {
            owner: WriterOwner::LegacyActive,
            engine_mode: EngineMode::V1Candidate,
            writer,
            durable_watermark,
            personal_exposure_allowed: true,
            migration_report: None,
            quarantined_auto: Vec::new(),
        }
    }

    pub fn owner(&self) -> WriterOwner {
        self.owner
    }

    pub fn engine_mode(&self) -> EngineMode {
        self.engine_mode
    }

    pub fn durable_deletion_watermark(&self) -> Epoch {
        Epoch(
            self.durable_watermark
                .0
                .max(self.writer.deletion_watermark().0),
        )
    }

    pub fn personal_exposure_allowed(&self) -> bool {
        self.personal_exposure_allowed
    }

    pub fn migration_report(&self) -> Option<&MigrationReport> {
        self.migration_report.as_ref()
    }

    pub fn quarantined_auto(&self) -> &[QuarantinedAutoItem] {
        &self.quarantined_auto
    }

    pub fn writer(&self) -> &ProfileWriter {
        &self.writer
    }

    pub fn storage_probes(&self) -> u64 {
        self.writer.storage_probes()
    }

    /// Run Stage 4 migration from explicit `user_store` TSV + trusted `memory_store` [`LoadReport`].
    ///
    /// * Blocks on corrupt/headerless manual TSV or any manual preservation diff.
    /// * Fails closed into `Quarantined` if `LoadReport` is degraded or has an isolation marker.
    /// * Quarantines untranslatable automatic facts without dropping manual records.
    /// * Preserves tombstones and monotonic deletion watermark.
    pub fn migrate_from_trusted(
        &mut self,
        manual_tsv: &str,
        memory_report: &LoadReport,
        now_secs: u64,
    ) -> Result<MigrationReport, BridgeError> {
        // 1. Verify MemoryStore trust before reading any automatic facts.
        if memory_report.degraded.is_some() || memory_report.isolation_marker {
            self.quarantine();
            return Err(BridgeError::UntrustedMemoryStore(memory_report.degraded));
        }

        // 2. Parse explicit manual TSV strictly (blocks on headerless legacy or corruption).
        let parsed_manual = parse_explicit_manual_tsv(manual_tsv)?;
        let manual_expected = parsed_manual.records.len();

        // 3. Apply tombstone-first recovery on legacy ConsolidatorState.
        let (recovered_consolidator, _recovery_report) = memory_report.state.clone().recover();
        let recovered_state = recovered_consolidator.export_state();

        let legacy_tombstones = translate_legacy_tombstones(
            &memory_report.state,
            memory_report.included_deletion_epoch,
        );
        let new_watermark = Epoch(
            self.durable_watermark
                .0
                .max(legacy_tombstones.watermark.0)
                .max(self.writer.deletion_watermark().0),
        );
        self.durable_watermark = new_watermark;

        // Seed tombstones and watermark into the V1 writer via backup restore barrier.
        let mut seed_backup = self.writer.export_backup();
        seed_backup.tombstones.merge(&legacy_tombstones);
        seed_backup.deletion_watermark = new_watermark;
        seed_backup.tombstones.watermark = new_watermark;
        self.writer.restore_from_backup(
            &seed_backup,
            new_watermark,
            Some(&seed_backup.tombstones),
            now_secs,
        )?;

        // 4. Import ALL explicit manual records and verify 100% preservation.
        for record in &parsed_manual.records {
            self.writer.upsert_manual(record.clone())?;
        }
        let exported_manual = self.writer.export_manual_only();
        if exported_manual.len() != manual_expected {
            return Err(BridgeError::ManualDiffBlocked {
                expected: manual_expected,
                migrated: exported_manual.len(),
            });
        }
        for expected in &parsed_manual.records {
            let found = exported_manual.iter().any(|actual| {
                actual.scope == expected.scope
                    && actual.canonical_key == expected.canonical_key
                    && actual.canonical_text == expected.canonical_text
                    && actual.kind == expected.kind
            });
            if !found {
                return Err(BridgeError::ManualDiffBlocked {
                    expected: manual_expected,
                    migrated: exported_manual.len(),
                });
            }
        }

        // 5. Translate surviving automatic facts; quarantine any untranslatable ones.
        self.quarantined_auto.clear();
        let mut quarantine_breakdown: BTreeMap<QuarantineReason, usize> = BTreeMap::new();
        let mut auto_translated = 0usize;
        let mut auto_tombstoned_skipped = 0usize;

        // Aggregate identical migrated facts across events (preserving distinct sessions & counts).
        let mut aggregated: BTreeMap<FactId, AutoFact> = BTreeMap::new();
        for event in recovered_state.events.values() {
            if recovered_state.tombstones.revokes(event.commit)
                || event.epoch < recovered_state.tombstones.clear_epoch()
            {
                auto_tombstoned_skipped += event.facts.len();
                continue;
            }
            for (fact_idx, fact) in event.facts.iter().enumerate() {
                let fact_key = FactKey::from_fact(event.scope, fact);
                if recovered_state.tombstones.blocks(&fact_key, event.seq) {
                    auto_tombstoned_skipped += 1;
                    continue;
                }
                let source_hash = event.commit.instance.wrapping_mul(0x9e37_79b9_7f4a_7c15)
                    ^ event.commit.counter.wrapping_mul(31)
                    ^ (fact_idx as u64);
                let legacy_kind = fact_kind_name(fact);
                match translate_legacy_fact(
                    event.scope,
                    fact,
                    event.session,
                    event.at,
                    new_watermark.0.saturating_add(1),
                    source_hash,
                ) {
                    Ok(translated) => {
                        if let Some(existing) = aggregated.get_mut(&translated.id) {
                            existing.folded_evidence += translated.folded_evidence;
                            existing.folded_time_secs =
                                existing.folded_time_secs.max(translated.folded_time_secs);
                            existing.count = existing.count.saturating_add(1);
                            existing
                                .sessions
                                .extend(translated.sessions.iter().copied());
                            existing
                                .folded_sessions
                                .extend(translated.folded_sessions.iter().copied());
                            existing.last_bucket = existing.last_bucket.max(translated.last_bucket);
                        } else {
                            aggregated.insert(translated.id, translated);
                        }
                    }
                    Err(reason) => {
                        *quarantine_breakdown.entry(reason).or_insert(0) += 1;
                        self.quarantined_auto.push(QuarantinedAutoItem {
                            reason,
                            scope: event.scope,
                            legacy_kind,
                        });
                    }
                }
            }
        }

        let (imported, skipped) = self
            .writer
            .import_migrated_auto_batch(aggregated.into_values(), now_secs)?;
        auto_translated += imported;
        auto_tombstoned_skipped += skipped;

        let report = MigrationReport {
            manual_expected,
            manual_migrated: exported_manual.len(),
            auto_translated,
            auto_quarantined: self.quarantined_auto.len(),
            auto_tombstoned_skipped,
            auxiliary_tsv_lines: parsed_manual.auxiliary_lines,
            deletion_watermark: self.durable_deletion_watermark(),
            quarantine_breakdown,
        };
        self.migration_report = Some(report.clone());
        Ok(report)
    }

    /// Convenience helper reading directly from a `user_store` path and a [`MemoryStore`].
    pub fn migrate_from_paths(
        &mut self,
        user_tsv_path: &Path,
        memory_store: &MemoryStore,
        now_secs: u64,
    ) -> Result<MigrationReport, BridgeError> {
        let tsv_text = match std::fs::read_to_string(user_tsv_path) {
            Ok(s) => s,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(BridgeError::Io(e.to_string())),
        };
        let load_report = memory_store.load();
        self.migrate_from_trusted(&tsv_text, &load_report, now_secs)
    }

    /// Step 1 of single-writer handoff: stop and drain the legacy writer.
    pub fn stop_legacy_writer(&mut self) -> Result<(), BridgeError> {
        match self.owner {
            WriterOwner::Quarantined => Err(BridgeError::Quarantined),
            WriterOwner::LegacyActive | WriterOwner::LegacyStopped => {
                self.owner = WriterOwner::LegacyStopped;
                Ok(())
            }
            WriterOwner::V1Active => Ok(()),
            WriterOwner::Disabled => Ok(()),
        }
    }

    /// Step 2 of single-writer handoff: activate V1 single writer ONLY after legacy writer
    /// is stopped and migration succeeded.
    pub fn activate_v1_writer(&mut self) -> Result<(), BridgeError> {
        if self.owner == WriterOwner::Quarantined {
            return Err(BridgeError::Quarantined);
        }
        if self.owner == WriterOwner::LegacyActive {
            return Err(BridgeError::LegacyWriterStillActive);
        }
        if self.migration_report.is_none() {
            return Err(BridgeError::MigrationNotCompleted);
        }
        self.owner = WriterOwner::V1Active;
        self.writer.set_state_kind(ProfileStateKind::Ready);
        Ok(())
    }

    /// Rebind session ACK gate after a focus/scope/epoch/deletion advance.
    pub fn rebind_session_gate(&mut self, stamp: &InputStamp) -> Result<(), BridgeError> {
        self.writer.rebind_session_gate(stamp)?;
        self.durable_watermark = Epoch(
            self.durable_watermark
                .0
                .max(self.writer.deletion_watermark().0),
        );
        Ok(())
    }

    /// Apply a verified [`AppliedBatch`] ONLY when V1 writer is the active single writer.
    pub fn apply_confirmed(
        &mut self,
        checked: AppliedBatch,
        ctx: ConfirmContext,
    ) -> Result<lueying_core::v1::profile::ApplyOutcome, BridgeError> {
        match self.owner {
            WriterOwner::LegacyActive | WriterOwner::LegacyStopped => {
                return Err(BridgeError::LegacyWriterStillActive);
            }
            WriterOwner::Quarantined => return Err(BridgeError::Quarantined),
            WriterOwner::Disabled => return Err(BridgeError::Profile(ProfileError::WriterClosed)),
            WriterOwner::V1Active => {}
        }
        Ok(self.writer.apply_confirmed(checked, ctx)?)
    }

    /// Exact commit revocation with dependent phrase cascade.
    pub fn revoke_commit(&mut self, commit_id: CommitId) -> RevokeReport {
        self.writer.revoke_commit(commit_id)
    }

    /// Delete a word and advance durable monotonic deletion watermark.
    pub fn delete_word(
        &mut self,
        scope: ProfileScope,
        canonical_text: &str,
    ) -> Result<DeletionReceipt, BridgeError> {
        let receipt = self.writer.delete_word(scope, canonical_text)?;
        self.durable_watermark = Epoch(self.durable_watermark.0.max(receipt.deletion_watermark.0));
        Ok(receipt)
    }

    /// Delete all automatic facts in a scope and advance durable deletion watermark.
    pub fn delete_scope(&mut self, scope: ProfileScope) -> Result<DeletionReceipt, BridgeError> {
        let receipt = self.writer.delete_scope(scope)?;
        self.durable_watermark = Epoch(self.durable_watermark.0.max(receipt.deletion_watermark.0));
        Ok(receipt)
    }

    /// Delete all automatic facts and advance durable deletion watermark.
    pub fn delete_all_auto(&mut self) -> Result<DeletionReceipt, BridgeError> {
        let receipt = self.writer.delete_all_auto()?;
        self.durable_watermark = Epoch(self.durable_watermark.0.max(receipt.deletion_watermark.0));
        Ok(receipt)
    }

    /// Advance the permission revocation barrier.
    pub fn revoke_permission(
        &mut self,
        new_grant: Grant,
    ) -> Result<RevocationReceipt, BridgeError> {
        Ok(self.writer.revoke_permission(new_grant)?)
    }

    /// Roll back the candidate engine to legacy computation WITHOUT ever rolling back
    /// `deletion_watermark` or re-enabling the legacy writer (SPEC-V1 §10 Stage 4).
    ///
    /// If `legacy_recognizes_watermark` is `false`, personal profile exposure is disabled
    /// while keeping the V1 personal service & deletion watermark intact.
    pub fn rollback_candidate_engine(
        &mut self,
        legacy_recognizes_watermark: bool,
    ) -> RollbackReceipt {
        self.engine_mode = EngineMode::LegacyCandidateFallback;
        // Never move durable_watermark backwards, never return ownership to LegacyActive!
        let preserved = self.durable_deletion_watermark();
        self.durable_watermark = preserved;
        self.personal_exposure_allowed = legacy_recognizes_watermark;
        RollbackReceipt {
            engine_mode: self.engine_mode,
            writer_owner: self.owner,
            preserved_deletion_watermark: preserved,
            personal_exposure_allowed: self.personal_exposure_allowed,
        }
    }

    /// Permission- and rollback-gated projection into an immutable [`ProfileSnapshot`].
    pub fn project(
        &self,
        scope: ProfileScope,
        grant: Grant,
        privacy: PrivacyState,
    ) -> ProfileSnapshot {
        if !self.personal_exposure_allowed
            || matches!(self.owner, WriterOwner::Quarantined | WriterOwner::Disabled)
        {
            return ProfileSnapshot::empty(
                scope,
                self.writer.revision(),
                self.writer.permission_epoch(),
                self.durable_deletion_watermark(),
            );
        }
        self.writer.project(scope, grant, privacy)
    }

    /// Restore from a backup snapshot while strictly enforcing the bridge's monotonic
    /// `durable_watermark` and optional durable tombstones.
    pub fn restore_from_backup(
        &mut self,
        backup: &DurableProfileBackup,
        external_tombstones: Option<&DeletionTombstones>,
        now_secs: u64,
    ) -> Result<usize, BridgeError> {
        let required = self.durable_deletion_watermark();
        let restored =
            self.writer
                .restore_from_backup(backup, required, external_tombstones, now_secs)?;
        self.durable_watermark = Epoch(
            self.durable_watermark
                .0
                .max(self.writer.deletion_watermark().0),
        );
        Ok(restored)
    }

    /// Export a portable backup of current V1 profile state.
    pub fn export_backup(&self) -> DurableProfileBackup {
        self.writer.export_backup()
    }

    /// Expose revision for diagnostics.
    pub fn revision(&self) -> Revision {
        self.writer.revision()
    }

    fn quarantine(&mut self) {
        self.owner = WriterOwner::Quarantined;
        self.personal_exposure_allowed = false;
        self.writer.set_state_kind(ProfileStateKind::Quarantined);
    }
}

fn fact_kind_name(fact: &MemoryFact) -> &'static str {
    match fact {
        MemoryFact::Word { .. } => "Word",
        MemoryFact::Sentence { .. } => "Sentence",
        MemoryFact::Constructed { .. } => "Constructed",
        MemoryFact::Transition { .. } => "Transition",
        MemoryFact::Raw { .. } => "Raw",
        MemoryFact::English { .. } => "English",
        MemoryFact::Mixed { .. } => "Mixed",
        MemoryFact::Correction { .. } => "Correction",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use lueying_core::v1::profile::ProfileView;
    use lueying_core::v1::{
        Assets, AuthorizedContext, Dispatcher, Event, HostResult, Intent, LearnPolicy, Options,
        Origin, ProfileId, Query, RawPos, RequestId, Scratch, Session, Solver, brain_stat, channel,
        solver, verify,
    };
    use lueying_memory::consolidate::{Consolidator, ControlCommand, StableEvent};
    use lueying_memory::event::{CommitId as MemCommitId, MemoryScope};

    fn grant(epoch: u64) -> Grant {
        Grant {
            epoch: Epoch(epoch),
            select: true,
            context: true,
            personal: true,
            learn: true,
            manage: true,
            extensions: false,
        }
    }

    fn stamp(raw: &str, scope: ProfileScope, epoch: u64, deletion: u64) -> InputStamp {
        InputStamp {
            raw: raw.into(),
            cursor: raw.len(),
            grant: grant(epoch),
            scope: scope.to_v1_scope(),
            deletion: Epoch(deletion),
            profile: ProfileId(9),
            ..Default::default()
        }
    }

    fn verified_batch(
        session: &mut Session,
        dispatcher: &mut Dispatcher,
        raw: &str,
        text: &str,
        policy: LearnPolicy,
    ) -> AppliedBatch {
        let mut s = session.stamp().clone();
        s.raw = raw.into();
        s.cursor = raw.len();
        session.reset(s.clone()).unwrap();
        // Produce real selected-action evidence, including the two edges of 北京.
        let engine = solver::CandidateEngine::new(
            channel::Lexicon::small(&[
                ("ni", "你"),
                ("mi", "密"),
                ("ce", "测"),
                ("bei", "北"),
                ("jing", "京"),
                ("hao", "好"),
            ]),
            brain_stat::StatBrain {
                lm: None,
                calibration: Default::default(),
            },
            Default::default(),
        );
        let assets = Assets {
            digest: s.assets,
            brain: engine.contract(),
        };
        let q = Query {
            raw,
            cursor: RawPos::new(raw, raw.len()).unwrap(),
            goal: s.goal.clone(),
            scheme: s.scheme,
            context: AuthorizedContext {
                left: "",
                right: "",
            },
            grant: s.grant,
            options: &Options { digest: s.options },
            assets: &assets,
            profile: lueying_core::v1::ProfileView {
                scope: s.scope,
                revision: s.profile_revision,
                permission_epoch: s.grant.epoch,
                index: None,
            },
            stamp: s,
        };
        let page = engine.solve(q, &mut Scratch(Vec::new()), None);
        let index = page
            .first_window()
            .iter()
            .position(|a| a.display.as_ref() == text)
            .unwrap();
        assert!(page.items()[index].learn.iter().all(|&l| l == policy));
        session.install(page).unwrap();
        let ticket = session.ticket(index).unwrap();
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

    fn empty_trusted_load_report() -> LoadReport {
        let dir = tempfile::tempdir().unwrap();
        let store = MemoryStore::new_unprotected_for_test(dir.path());
        store.load()
    }

    #[test]
    fn migrate_check_manual_preservation_and_diff_blocking() {
        let manual_tsv = format!(
            "{EXPLICIT_TSV_HEADER}\n\
             p\tni'hao\t你好\n\
             w\tlue'ying\t掠影\t5\t3.0\t1000\t0\n\
             r\txi'an\t西安\t2\t1.5\t1000\n\
             e\tgithub\tGitHub\t4\t4\t1000\n\
             d\tni'hao\t泥豪\t4\n"
        );
        let load = empty_trusted_load_report();
        let mut bridge = ProfileBridge::new_legacy_active(&stamp("ni", ProfileScope::Global, 0, 0));
        let report = bridge
            .migrate_from_trusted(&manual_tsv, &load, 2000)
            .unwrap();

        assert_eq!(report.manual_expected, 5);
        assert_eq!(report.manual_migrated, 5);
        assert_eq!(report.auto_quarantined, 0);

        let snap = bridge.project(ProfileScope::Global, grant(0), PrivacyState::Normal);
        let pin_hits = snap.lookup_exact_reading("ni'hao", 2000);
        assert_eq!(pin_hits[0].canonical_text, "你好");
        assert_eq!(pin_hits[0].score.pin_order, Some(0));
        assert!(
            snap.score_candidate("ni'hao", "泥豪", 2000)
                .demotion_penalty
                < 0.0
        );
        assert_eq!(
            snap.lookup_folded_latin("git", 2000, 5)[0].canonical_text,
            "GitHub"
        );

        // Headerless legacy TSV MUST NOT silently enter manual store.
        let legacy_no_header = "w\tni\t你\t3\t1.0\t100\t0\n";
        let mut b2 = ProfileBridge::new_legacy_active(&stamp("ni", ProfileScope::Global, 0, 0));
        assert!(matches!(
            b2.migrate_from_trusted(legacy_no_header, &load, 2000),
            Err(BridgeError::LegacyManualHeaderless { records: 1 })
        ));

        // Corrupt manual line or internal token ID in manual TSV MUST block migration.
        let corrupt_tsv = format!("{EXPLICIT_TSV_HEADER}\np\ttok#42\t非法词\n");
        assert!(matches!(
            b2.migrate_from_trusted(&corrupt_tsv, &load, 2000),
            Err(BridgeError::CorruptManualStore { line: 2, .. })
        ));
        println!("METRIC manual_preserved 5");
    }

    #[test]
    fn migrate_check_untranslatable_auto_quarantine() {
        let dir = tempfile::tempdir().unwrap();
        #[cfg(windows)]
        let mut store = MemoryStore::new(dir.path().join("memory"));
        #[cfg(not(windows))]
        let mut store = MemoryStore::with_protector(
            dir.path().join("memory"),
            Box::new(crate::memory_store::test_support::envelope(6)),
        );
        let mut consolidator = Consolidator::new();

        // Enqueue mix of translatable (Word, English) and untranslatable (Transition, Constructed,
        // Mixed, overlong Sentence, internal token ID, Session-scoped) automatic facts.
        let events = [
            StableEvent::new(
                MemCommitId {
                    instance: 1,
                    counter: 1,
                },
                1,
                MemoryScope::Global,
                1000,
                vec![MemoryFact::Word {
                    key: "ce'shi".into(),
                    word: "测试".into(),
                }],
            ),
            StableEvent::new(
                MemCommitId {
                    instance: 1,
                    counter: 2,
                },
                2,
                MemoryScope::Global,
                1001,
                vec![MemoryFact::Word {
                    key: "ce'shi".into(),
                    word: "测试".into(),
                }],
            ),
            StableEvent::new(
                MemCommitId {
                    instance: 1,
                    counter: 3,
                },
                1,
                MemoryScope::Domain(ScopeId(77)),
                1002,
                vec![MemoryFact::English {
                    word: "ChatGPT".into(),
                }],
            ),
            StableEvent::new(
                MemCommitId {
                    instance: 1,
                    counter: 4,
                },
                1,
                MemoryScope::Global,
                1003,
                vec![
                    MemoryFact::Transition {
                        previous: "我".into(),
                        next: "们".into(),
                    },
                    MemoryFact::Constructed {
                        text: "无读音短语".into(),
                    },
                    MemoryFact::Mixed {
                        text: "用Rust".into(),
                    },
                    MemoryFact::Sentence {
                        key: "yi'er'san'si'wu'liu'qi'ba'jiu".into(),
                        text: "一二三四五六七八九".into(),
                    },
                    MemoryFact::Word {
                        key: "tok#999".into(),
                        word: "内部编号".into(),
                    },
                ],
            )
            .with_continuity(true),
            StableEvent::new(
                MemCommitId {
                    instance: 1,
                    counter: 5,
                },
                1,
                MemoryScope::Session(5),
                1004,
                vec![MemoryFact::Word {
                    key: "lin'shi".into(),
                    word: "临时".into(),
                }],
            ),
        ];
        for ev in events {
            consolidator.enqueue_stable(ev);
        }
        consolidator.step(64);
        store.save_at(&consolidator.export_state(), 3).unwrap();
        let manual_tsv = dir.path().join("user.tsv");
        std::fs::write(
            &manual_tsv,
            format!("{EXPLICIT_TSV_HEADER}\np\tshou'gong\t手工\n"),
        )
        .unwrap();
        let mut bridge = ProfileBridge::new_legacy_active(&stamp("ce", ProfileScope::Global, 0, 0));
        let report = bridge
            .migrate_from_paths(&manual_tsv, &store, 2000)
            .unwrap();

        assert_eq!(
            report.manual_migrated, 1,
            "manual records must be 100% preserved"
        );
        assert_eq!(report.auto_translated, 2, "Word '测试' + English 'ChatGPT'");
        assert_eq!(
            report.auto_quarantined, 6,
            "5 untranslatable global facts + 1 session fact"
        );
        assert_eq!(report.deletion_watermark, Epoch(3));

        // Verify valid translated facts are accessible strictly within their scopes.
        let snap_g = bridge.project(ProfileScope::Global, grant(0), PrivacyState::Normal);
        assert_eq!(snap_g.lookup_exact_reading("ce'shi", 2000).len(), 1);
        assert!(snap_g.lookup_folded_latin("chat", 2000, 5).is_empty());
        let snap_d = bridge.project(
            ProfileScope::Domain(ScopeId(77)),
            grant(0),
            PrivacyState::Normal,
        );
        assert_eq!(
            snap_d.lookup_folded_latin("chat", 2000, 5)[0].canonical_text,
            "ChatGPT"
        );
        println!(
            "METRIC auto_translated {} \nMETRIC auto_quarantined {}",
            report.auto_translated, report.auto_quarantined
        );
    }

    #[test]
    fn migrate_check_single_writer_handoff_enforced() {
        let s = stamp("ni", ProfileScope::Global, 0, 0);
        let mut bridge = ProfileBridge::new_legacy_active(&s);
        let mut session = Session::new(s).unwrap();
        let mut disp = Dispatcher::default();

        // While legacy writer is active, V1 writer MUST reject confirmed batches.
        let b1 = verified_batch(&mut session, &mut disp, "ni", "你", LearnPolicy::Chinese);
        assert_eq!(
            bridge.apply_confirmed(b1.clone(), ConfirmContext::explicit_word("ni", 1, 1000)),
            Err(BridgeError::LegacyWriterStillActive)
        );
        // Activating V1 before stopping legacy writer fails.
        assert_eq!(
            bridge.activate_v1_writer(),
            Err(BridgeError::LegacyWriterStillActive)
        );

        // Stop legacy writer, but before migration finishes, activation still fails.
        bridge.stop_legacy_writer().unwrap();
        assert_eq!(
            bridge.activate_v1_writer(),
            Err(BridgeError::MigrationNotCompleted)
        );

        // Complete migration, then activate V1 writer -> now confirmed events succeed!
        let load = empty_trusted_load_report();
        bridge.migrate_from_trusted("", &load, 1000).unwrap();
        bridge.activate_v1_writer().unwrap();
        assert_eq!(bridge.owner(), WriterOwner::V1Active);

        let outcome = bridge
            .apply_confirmed(b1, ConfirmContext::explicit_word("ni", 1, 1000))
            .unwrap();
        assert_eq!(outcome.applied_facts, 1);
        println!("METRIC handoff_enforced 1");
    }

    #[test]
    fn migrate_check_deletion_watermark_preserved_across_engine_rollback() {
        let s = stamp("mi", ProfileScope::Global, 0, 0);
        let mut bridge = ProfileBridge::new_legacy_active(&s);
        let load = empty_trusted_load_report();
        bridge.migrate_from_trusted("", &load, 1000).unwrap();
        bridge.stop_legacy_writer().unwrap();
        bridge.activate_v1_writer().unwrap();

        let mut session = Session::new(s).unwrap();
        let mut disp = Dispatcher::default();
        let b = verified_batch(&mut session, &mut disp, "mi", "密", LearnPolicy::Chinese);
        bridge
            .apply_confirmed(b, ConfirmContext::explicit_word("mi", 1, 1000))
            .unwrap();

        // Advance deletion watermark to 2 via two deletions.
        let d1 = bridge.delete_word(ProfileScope::Global, "密").unwrap();
        let d2 = bridge
            .delete_scope(ProfileScope::Domain(ScopeId(5)))
            .unwrap();
        assert_eq!(d1.deletion_watermark, Epoch(1));
        assert_eq!(d2.deletion_watermark, Epoch(2));

        // Roll back candidate engine to legacy engine that does NOT recognize deletion watermark.
        let rb = bridge.rollback_candidate_engine(false);
        assert_eq!(rb.engine_mode, EngineMode::LegacyCandidateFallback);
        assert_eq!(
            rb.writer_owner,
            WriterOwner::V1Active,
            "legacy writer must NOT be re-enabled"
        );
        assert_eq!(
            rb.preserved_deletion_watermark,
            Epoch(2),
            "rolling back candidate engine MUST NEVER roll back deletion watermark"
        );
        assert!(!rb.personal_exposure_allowed);
        assert_eq!(bridge.durable_deletion_watermark(), Epoch(2));

        // Projection is disabled cleanly (0 probes) when legacy cannot honor watermark.
        let probes = bridge.storage_probes();
        let snap = bridge.project(ProfileScope::Global, grant(0), PrivacyState::Normal);
        assert!(snap.is_empty());
        assert!(snap.contract_view().index.is_none());
        assert_eq!(bridge.storage_probes(), probes);
        println!("METRIC watermark_preserved 2");
    }

    #[test]
    fn g4_privacy_unknown_private_empty_zero_probes() {
        let s = stamp("ni", ProfileScope::Global, 1, 0);
        let mut bridge = ProfileBridge::new_legacy_active(&s);
        let load = empty_trusted_load_report();
        let manual_tsv = format!("{EXPLICIT_TSV_HEADER}\np\tni\t你\n");
        bridge
            .migrate_from_trusted(&manual_tsv, &load, 1000)
            .unwrap();
        bridge.stop_legacy_writer().unwrap();
        bridge.activate_v1_writer().unwrap();

        let probes_before = bridge.storage_probes();
        for privacy in [PrivacyState::Unknown, PrivacyState::Private] {
            let snap = bridge.project(ProfileScope::Global, grant(1), privacy);
            assert!(snap.is_empty());
            assert!(!snap.is_authorized());
            assert!(snap.contract_view().index.is_none());
            assert!(snap.lookup_exact_reading("ni", 1000).is_empty());
        }
        let unauth_grant = Grant {
            personal: false,
            ..grant(1)
        };
        let snap_unauth = bridge.project(ProfileScope::Global, unauth_grant, PrivacyState::Normal);
        assert!(snap_unauth.is_empty());
        assert!(snap_unauth.contract_view().index.is_none());
        assert_eq!(
            bridge.storage_probes(),
            probes_before,
            "Unknown/Private/unauthorized MUST NOT retrieve private records"
        );
        println!("METRIC privacy_zero_probes 1");
    }

    #[test]
    fn g4_cross_app_isolation_and_single_source_dedup() {
        let dom_a = ProfileScope::Domain(ScopeId(10));
        let dom_b = ProfileScope::Domain(ScopeId(20));
        let s_a = stamp("ce", dom_a, 0, 0);
        let mut bridge = ProfileBridge::new_legacy_active(&s_a);
        let load = empty_trusted_load_report();
        bridge.migrate_from_trusted("", &load, 1000).unwrap();
        bridge.stop_legacy_writer().unwrap();
        bridge.activate_v1_writer().unwrap();

        let mut sess_a = Session::new(s_a).unwrap();
        let mut disp = Dispatcher::default();
        let b_a = verified_batch(&mut sess_a, &mut disp, "ce", "测", LearnPolicy::Chinese);
        bridge
            .apply_confirmed(b_a, ConfirmContext::explicit_word("ce", 1, 1000))
            .unwrap();

        // Zero cross-domain leakage or auto-promotion to Global or Domain B.
        for other in [dom_b, ProfileScope::Global] {
            let snap = bridge.project(other, grant(0), PrivacyState::Normal);
            assert!(snap.lookup_exact_reading("ce", 1000).is_empty());
        }

        // Now also confirm "测" in Global; Domain A must not double-count Domain + Global.
        let s_g = stamp("ce", ProfileScope::Global, 0, 0);
        bridge.rebind_session_gate(&s_g).unwrap();
        let mut sess_g = Session::new(s_g).unwrap();
        let b_g = verified_batch(&mut sess_g, &mut disp, "ce", "测", LearnPolicy::Chinese);
        bridge
            .apply_confirmed(b_g, ConfirmContext::explicit_word("ce", 2, 1000))
            .unwrap();

        let score_g = bridge
            .project(ProfileScope::Global, grant(0), PrivacyState::Normal)
            .score_candidate("ce", "测", 1000)
            .auto_score;
        let score_a = bridge
            .project(dom_a, grant(0), PrivacyState::Normal)
            .score_candidate("ce", "测", 1000)
            .auto_score;
        assert!((score_a - score_g).abs() < 1e-12);
        println!("METRIC cross_app_isolated 1");
    }

    #[test]
    fn g4_commit_undo_and_dependent_phrase_cascade() {
        let s = stamp("bei", ProfileScope::Global, 0, 0);
        let mut bridge = ProfileBridge::new_legacy_active(&s);
        let load = empty_trusted_load_report();
        bridge.migrate_from_trusted("", &load, 1000).unwrap();
        bridge.stop_legacy_writer().unwrap();
        bridge.activate_v1_writer().unwrap();

        let mut session = Session::new(s).unwrap();
        let mut disp = Dispatcher::default();

        let b1 = verified_batch(&mut session, &mut disp, "bei", "北", LearnPolicy::Chinese);
        let c1 = b1.receipt().parts[0].commit_id;
        bridge
            .apply_confirmed(b1, ConfirmContext::explicit_word("bei", 1, 1000))
            .unwrap();

        let b2 = verified_batch(&mut session, &mut disp, "jing", "京", LearnPolicy::Chinese);
        let c2 = b2.receipt().parts[0].commit_id;
        bridge
            .apply_confirmed(b2, ConfirmContext::explicit_word("jing", 1, 1001))
            .unwrap();

        // Construct phrase "北京" with 3 confirmations across 2 sessions, first tied to [c1, c2].
        for (sid, ts, parents) in [
            (1, 1002, vec![c1, c2]),
            (2, 2000, vec![]),
            (2, 2001, vec![]),
        ] {
            let bp = verified_batch(
                &mut session,
                &mut disp,
                "beijing",
                "北京",
                LearnPolicy::Chinese,
            );
            bridge
                .apply_confirmed(
                    bp,
                    ConfirmContext::constructed_phrase("bei'jing", sid, ts, parents),
                )
                .unwrap();
        }
        assert_eq!(
            bridge
                .project(ProfileScope::Global, grant(0), PrivacyState::Normal)
                .lookup_exact_reading("bei'jing", 2001)
                .len(),
            1
        );

        let rev = bridge.revoke_commit(c1);
        assert!(rev.revoked_commits.len() >= 2);
        let snap = bridge.project(ProfileScope::Global, grant(0), PrivacyState::Normal);
        assert!(snap.lookup_exact_reading("bei", 2001).is_empty());
        assert!(snap.lookup_exact_reading("bei'jing", 2001).is_empty());
        assert_eq!(snap.lookup_exact_reading("jing", 2001).len(), 1);
        println!("METRIC cascade_revoked {}", rev.revoked_commits.len());
    }

    #[test]
    fn g4_revocation_epoch_invalidation() {
        let s = stamp("hao", ProfileScope::Global, 1, 0);
        let mut bridge = ProfileBridge::new_legacy_active(&s);
        let load = empty_trusted_load_report();
        bridge.migrate_from_trusted("", &load, 1000).unwrap();
        bridge.stop_legacy_writer().unwrap();
        bridge.activate_v1_writer().unwrap();

        let mut session = Session::new(s).unwrap();
        let mut disp = Dispatcher::default();
        let b1 = verified_batch(&mut session, &mut disp, "hao", "好", LearnPolicy::Chinese);
        bridge
            .apply_confirmed(b1, ConfirmContext::explicit_word("hao", 1, 1000))
            .unwrap();
        let snap_v1 = bridge.project(ProfileScope::Global, grant(1), PrivacyState::Normal);
        assert_eq!(snap_v1.lookup_exact_reading("hao", 1000).len(), 1);

        // Advance permission epoch to 2 with personal=false, learn=false (revoke without deleting).
        let mut revoked = grant(2);
        revoked.personal = false;
        revoked.learn = false;
        let rec = bridge.revoke_permission(revoked).unwrap();
        assert_eq!(rec.permission_epoch, Epoch(2));
        assert!(!snap_v1.is_valid_for(
            bridge.writer().permission_epoch(),
            bridge.durable_deletion_watermark()
        ));

        // Stale in-flight batch at epoch 1 is rejected.
        let b_stale = verified_batch(&mut session, &mut disp, "ni", "你", LearnPolicy::Chinese);
        assert_eq!(
            bridge.apply_confirmed(b_stale, ConfirmContext::explicit_word("ni", 1, 1005)),
            Err(BridgeError::Profile(ProfileError::StalePermissionEpoch))
        );

        // Re-authorizing at epoch 3 restores access to non-deleted record "好".
        let reauth = grant(3);
        bridge.revoke_permission(reauth).unwrap();
        let snap_v3 = bridge.project(ProfileScope::Global, reauth, PrivacyState::Normal);
        assert_eq!(snap_v3.lookup_exact_reading("hao", 1005).len(), 1);
        println!("METRIC epoch_invalidated 1");
    }

    #[test]
    fn g5_deletion_non_resurrection_across_ab_backup_slots() {
        // Part A: Real MemoryStore A/B slot fallback with corrupt active slot B + tombstones.
        let dir = tempfile::tempdir().unwrap();
        let mut store = MemoryStore::new_unprotected_for_test(dir.path());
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
                key: "mi'ma".into(),
                word: "秘密".into(),
            }],
        ));
        consolidator.enqueue_stable(StableEvent::new(
            MemCommitId {
                instance: 1,
                counter: 2,
            },
            1,
            MemoryScope::Global,
            1001,
            vec![MemoryFact::Word {
                key: "pu'tong".into(),
                word: "普通".into(),
            }],
        ));
        consolidator.step(64);
        // Save to slot A (contains both "秘密" and "普通").
        let save_a = store.save_at(&consolidator.export_state(), 1).unwrap();

        // Delete "秘密" -> advances tombstone & saves to slot B at deletion epoch 2.
        consolidator.enqueue_control(ControlCommand::DeleteWord {
            scope: MemoryScope::Global,
            word: "秘密".into(),
        });
        consolidator.step(64);
        let save_b = store.save_at(&consolidator.export_state(), 2).unwrap();
        assert_ne!(save_a.slot, save_b.slot);

        // Corrupt slot B (active slot) so MemoryStore falls back to older backup slot A!
        let corrupt_file = match save_b.slot {
            crate::memory_store::Slot::A => crate::memory_store::SNAPSHOT_A_FILE,
            crate::memory_store::Slot::B => crate::memory_store::SNAPSHOT_B_FILE,
        };
        std::fs::write(dir.path().join(corrupt_file), b"CORRUPTED_SLOT_B").unwrap();

        // Reload via MemoryStore -> falls back to slot A, merges tombstones -> migrate to V1.
        let recovered_store = MemoryStore::new_unprotected_for_test(dir.path());
        let load = recovered_store.load();
        assert!(load.degraded.is_none());
        let mut bridge = ProfileBridge::new_legacy_active(&stamp("mi", ProfileScope::Global, 0, 0));
        bridge.migrate_from_trusted("", &load, 2000).unwrap();
        bridge.stop_legacy_writer().unwrap();
        bridge.activate_v1_writer().unwrap();

        let snap = bridge.project(ProfileScope::Global, grant(0), PrivacyState::Normal);
        assert!(
            snap.lookup_exact_reading("mi'ma", 2000).is_empty(),
            "deleted word MUST NOT resurrect from backup slot A"
        );
        assert_eq!(
            snap.lookup_exact_reading("pu'tong", 2000).len(),
            1,
            "non-deleted word must survive slot fallback"
        );

        // Part B: V1 DurableProfileBackup stale slot restoration without tombstones rejected,
        // and with durable tombstones has strictly 0 resurrections.
        let pre_del_backup = bridge.export_backup();
        let del = bridge.delete_word(ProfileScope::Global, "普通").unwrap();
        assert!(del.deletion_watermark.0 >= 3);
        let durable_tombs = bridge.writer().tombstones().clone();

        assert_eq!(
            bridge.restore_from_backup(&pre_del_backup, None, 3000),
            Err(BridgeError::Profile(ProfileError::StaleDeletionWatermark))
        );
        let restored = bridge
            .restore_from_backup(&pre_del_backup, Some(&durable_tombs), 3000)
            .unwrap();
        assert_eq!(restored, 0);
        assert!(
            bridge
                .project(ProfileScope::Global, grant(0), PrivacyState::Normal)
                .lookup_exact_reading("pu'tong", 3000)
                .is_empty()
        );
        println!("METRIC resurrections 0");
    }

    #[test]
    fn g5_untrusted_corrupt_store_fails_closed_quarantined() {
        let dir = tempfile::tempdir().unwrap();
        // Create corrupt store evidence so MemoryStore::load returns degraded.
        std::fs::write(dir.path().join(crate::memory_store::METADATA_FILE), b"BAD").unwrap();
        let store = MemoryStore::new_unprotected_for_test(dir.path());
        let load = store.load();
        assert!(load.degraded.is_some());

        let mut bridge = ProfileBridge::new_legacy_active(&stamp("ni", ProfileScope::Global, 0, 0));
        assert!(matches!(
            bridge.migrate_from_trusted("", &load, 1000),
            Err(BridgeError::UntrustedMemoryStore(Some(_)))
        ));
        assert_eq!(bridge.owner(), WriterOwner::Quarantined);
        assert!(!bridge.personal_exposure_allowed());
        assert!(
            bridge
                .project(ProfileScope::Global, grant(0), PrivacyState::Normal)
                .is_empty()
        );
        println!("METRIC fail_closed_quarantined 1");
    }
}
