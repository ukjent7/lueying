//! V1 个人库会话与显式手工词条导入。
use std::path::Path;

use lueying_core::v1::profile::{
    ConfirmContext, DeletionReceipt, DeletionTombstones, DurableProfileBackup, LanguageTag,
    ManualKind, ManualRecord, PrivacyState, ProfileError, ProfileScope, ProfileSnapshot,
    ProfileStateKind, ProfileWriter, RevocationReceipt, RevokeReport, ScopeId, ScoringParams,
    fold_latin_key, normalize_reading_key, validate_canonical_text,
};
use lueying_core::v1::{AppliedBatch, CommitId, Epoch, Grant, InputStamp, Revision};
/// 一次成功写盘之后可以诚实签发的耐久 ACK 等级。
///
/// 调用方不得把 [`Self::ProcessCrashSafe`] 当成掉电耐久,也不得把
/// [`Self::MemoryOnlyUnverified`] 当成已落盘。只有所有必需的文件刷写、
/// 原子替换、Windows 句柄级身份核验与目录刷写都成功时,才签发
/// [`Self::PowerLossVerified`]。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Ord, PartialOrd)]
pub enum DurabilityAckLevel {
    /// 只在内存中,未证明任何持久化。绝不作为 `save` 的成功 ACK。
    #[default]
    MemoryOnlyUnverified,
    /// 文件内容与原子替换已完成并刷写,可承受进程崩溃;但目录项/卷级掉电
    /// 顺序未被本机证明。
    ProcessCrashSafe,
    /// 文件、原子替换、句柄级身份核验与父目录刷写全部成功;本机可签发
    /// 掉电耐久 ACK。
    PowerLossVerified,
}

impl DurabilityAckLevel {
    /// 是否可承受掉电。
    pub const fn is_power_loss_verified(self) -> bool {
        matches!(self, Self::PowerLossVerified)
    }

    /// 是否至少可承受进程崩溃。
    pub const fn is_process_crash_safe(self) -> bool {
        matches!(self, Self::ProcessCrashSafe | Self::PowerLossVerified)
    }
}

/// Exact v2 explicit manual header written by `user_store.rs`.
pub const EXPLICIT_TSV_HEADER: &str = "#lueying-user-tsv\tv2\tsource=explicit";

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeError {
    Io(String),
    LegacyManualHeaderless { records: usize },
    CorruptManualStore { line: usize, detail: &'static str },
    ManualDiffBlocked { expected: usize, migrated: usize },
    Quarantined,
    Profile(ProfileError),
}

impl From<ProfileError> for BridgeError {
    fn from(value: ProfileError) -> Self {
        Self::Profile(value)
    }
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

pub struct ProfileBridge {
    writer: ProfileWriter,
    durable_watermark: Epoch,
    personal_exposure_allowed: bool,
}
impl ProfileBridge {
    /// Fresh instance-local store. Never opens or imports the durable Legacy profile.
    pub(crate) fn isolated_volatile(stamp: &InputStamp) -> Self {
        Self::projection(stamp, ProfileStateKind::Volatile)
    }

    pub(crate) fn projection(stamp: &InputStamp, kind: ProfileStateKind) -> Self {
        let writer = ProfileWriter::with_params(stamp, ScoringParams::default(), kind);
        Self {
            durable_watermark: writer.deletion_watermark(),
            writer,
            personal_exposure_allowed: true,
        }
    }

    pub fn new(stamp: &InputStamp) -> Self {
        Self::projection(stamp, ProfileStateKind::Ready)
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

    pub fn writer(&self) -> &ProfileWriter {
        &self.writer
    }

    pub fn storage_probes(&self) -> u64 {
        self.writer.storage_probes()
    }

    pub fn import_manual(&mut self, manual_tsv: &str) -> Result<(), BridgeError> {
        let parsed_manual = parse_explicit_manual_tsv(manual_tsv)?;
        let manual_expected = parsed_manual.records.len();
        if parsed_manual.auxiliary_lines != 0 {
            return Err(BridgeError::CorruptManualStore {
                line: 0,
                detail: "unsupported auxiliary records",
            });
        }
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

    pub fn disable_exposure(&mut self) {
        self.personal_exposure_allowed = false;
    }
    pub fn project(
        &self,
        scope: ProfileScope,
        grant: Grant,
        privacy: PrivacyState,
    ) -> ProfileSnapshot {
        if !self.personal_exposure_allowed {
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

    #[test]
    fn g4_privacy_unknown_private_empty_zero_probes() {
        let s = stamp("ni", ProfileScope::Global, 1, 0);
        let mut bridge = ProfileBridge::new(&s);
        let manual_tsv = format!("{EXPLICIT_TSV_HEADER}\np\tni\t你\n");
        bridge.import_manual(&manual_tsv).unwrap();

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
        let mut bridge = ProfileBridge::new(&s_a);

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
        let mut bridge = ProfileBridge::new(&s);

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
        let mut bridge = ProfileBridge::new(&s);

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
    fn migrate_check_manual_preservation_and_diff_blocking() {
        let manual_tsv = format!(
            "{EXPLICIT_TSV_HEADER}\n\
             p\tni'hao\t你好\n\
             w\tlue'ying\t掠影\t5\t3.0\t1000\t0\n\
             r\txi'an\t西安\t2\t1.5\t1000\n\
             e\tgithub\tGitHub\t4\t4\t1000\n\
             d\tni'hao\t泥豪\t4\n"
        );
        let mut bridge = ProfileBridge::new(&stamp("ni", ProfileScope::Global, 0, 0));
        bridge.import_manual(&manual_tsv).unwrap();
        assert_eq!(bridge.writer().export_manual_only().len(), 5);
        assert_eq!(bridge.writer().auto_fact_count(), 0);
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
        let mut b2 = ProfileBridge::new(&stamp("ni", ProfileScope::Global, 0, 0));
        assert!(matches!(
            b2.import_manual(legacy_no_header),
            Err(BridgeError::LegacyManualHeaderless { records: 1 })
        ));

        // Corrupt manual line or internal token ID in manual TSV MUST block migration.
        let corrupt_tsv = format!("{EXPLICIT_TSV_HEADER}\np\ttok#42\t非法词\n");
        assert!(matches!(
            b2.import_manual(&corrupt_tsv),
            Err(BridgeError::CorruptManualStore { line: 2, .. })
        ));
        println!("METRIC manual_preserved 5");
    }
}
