//! Stage 4 personal profile projection, scoring, and single-writer state (SPEC-V1 §8).
//!
//! Design invariants:
//! * Immutable read-only [`ProfileSnapshot`] implementing [`ProfileView`] and bridging to
//!   [`super::ProfileView`]. Frozen candidate pages may safely retain an older snapshot.
//! * Permission-gated projection: `Unknown`, `Private`, unauthorized (`!grant.personal`),
//!   revoked (`grant.epoch < permission_epoch`), or disabled/quarantined states return an
//!   empty view directly with **zero** internal storage lookups (never retrieve and zero).
//! * Stable cross-package keys only: canonical text + canonical reading / folded Latin +
//!   opaque local [`ScopeId`]. Never persists dictionary or package token IDs.
//! * Single-writer [`ProfileWriter`] mutates automatic memory **only** from Stage 1 verified
//!   [`AppliedBatch`] values passing [`super::confirm`].
//! * Exact `commitId` revocation cascades to dependent constructed phrases; parent commits
//!   are never folded out of the 2,048-commit window while a dependent phrase remains in it.
//! * Deletion tombstones + monotonic durable `deletion_watermark` prevent resurrection from
//!   backup slots or older snapshots.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use super::sensitive::is_sensitive;
/// 输入范围的隐私状态。`Unknown` 表示探测失败或结果不可信,按私密处理。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum PrivacyState {
    /// 未探测、读取失败或探测过程 panic;不得读取/采集宿主正文。
    #[default]
    Unknown,
    /// 普通输入范围;仍需与其余约束取交集。
    Normal,
    /// 密码、无痕或显式私密范围;不得读取/采集/持久化任何正文。
    Private,
}

impl PrivacyState {
    /// `Unknown` 与 `Private` 都禁止宿主正文与个人记忆。
    pub const fn is_restricted(self) -> bool {
        matches!(self, Self::Unknown | Self::Private)
    }
}
/// 本地随机生成、不可读的作用域标识。
///
/// 它只由本地随机状态产生,绝不能由窗口标题、文件路径、URL、聊天对象或
/// 正文摘要派生,也不进入任何可读的持久化字段。0 表示尚未分配(测试占位),
/// 正式作用域由后续持久化层分配非零值。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash, PartialOrd, Ord)]
pub struct ScopeId(pub u64);

impl ScopeId {
    /// 尚未分配的作用域标识;不会匹配任何正式分域。
    pub const UNASSIGNED: Self = Self(0);

    /// 是否已由本地随机源分配。
    pub const fn is_assigned(self) -> bool {
        self.0 != 0
    }
}

use super::{
    AppliedBatch, CommitId, Epoch, Grant, InputStamp, LearnPolicy, ProfileId, ProfileIndex,
    ProfileView as ContractProfileView, ProfileWriter as AckGate, Reject, Revision, Scope, confirm,
    visible,
};

/// Maximum number of recent commits retained with exact per-commit reversible deltas.
pub const MAX_RECENT_COMMITS: usize = 2_048;
/// Maximum number of automatic lexemes retained before evicting the lowest-utility entry.
pub const MAX_AUTO_LEXEMES: usize = 10_000;
/// Maximum number of explicit manual records before rejecting new manual inserts loudly.
pub const MAX_MANUAL_RECORDS: usize = 16_384;
/// Maximum UTF-8 byte length for canonical keys and texts.
pub const MAX_KEY_BYTES: usize = 256;
/// Maximum UTF-8 byte length for canonical text surfaces.
pub const MAX_TEXT_BYTES: usize = 256;
/// Maximum Unicode scalar count for canonical keys and texts.
pub const MAX_TEXT_CHARS: usize = 64;
/// Maximum visible extended grapheme clusters for an automatically constructed phrase.
pub const MAX_PHRASE_VISIBLE_CHARS: usize = 8;
/// Minimum distinct sessions required for durable automatic promotion.
pub const MIN_AUTO_PROMOTE_SESSIONS: usize = 2;
/// Minimum confirmations required before an automatically constructed phrase is promoted.
pub const MIN_PHRASE_CONFIRMATIONS: u32 = 3;
/// Minimum distinct sessions required before an automatically constructed phrase is promoted.
pub const MIN_PHRASE_SESSIONS: usize = 2;
/// Time bucket width (seconds) for coarse `last_bucket` timestamps.
pub const DEFAULT_BUCKET_SECS: u64 = 3_600;
/// Maximum distinct session IDs retained per automatic fact.
const MAX_SESSIONS_PER_FACT: usize = 64;

/// Opaque local scope partitioning. Automatic facts in `Domain(id)` never auto-promote
/// into `Global` or any other `Domain(other)`.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum ProfileScope {
    #[default]
    Global,
    /// Opaque local non-zero application/domain identifier.
    Domain(#[serde(with = "scope_codec")] ScopeId),
}

impl ProfileScope {
    pub const fn from_v1_scope(scope: Scope) -> Self {
        if scope.0 == 0 {
            Self::Global
        } else {
            Self::Domain(ScopeId(scope.0))
        }
    }

    pub const fn to_v1_scope(self) -> Scope {
        match self {
            Self::Global => Scope(0),
            Self::Domain(id) => Scope(id.0),
        }
    }

    pub const fn domain_id(self) -> Option<ScopeId> {
        match self {
            Self::Global => None,
            Self::Domain(id) => Some(id),
        }
    }
}

/// Stable fact identifier derived solely from `(scope, kind, canonical_key, canonical_text, prev)`.
/// Never embeds dictionary or asset package token IDs.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub struct FactId(pub u64);

impl FactId {
    pub fn stable(
        scope: ProfileScope,
        kind: AutoFactKind,
        canonical_key: &str,
        canonical_text: &str,
        optional_prev: Option<&str>,
    ) -> Self {
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |bytes: &[u8]| {
            for &b in bytes {
                h ^= u64::from(b);
                h = h.wrapping_mul(0x0000_0100_0000_01b3);
            }
            h ^= 0xff;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        match scope {
            ProfileScope::Global => mix(&[0]),
            ProfileScope::Domain(id) => {
                mix(&[1]);
                mix(&id.0.to_le_bytes());
            }
        }
        mix(&[kind as u8]);
        mix(canonical_key.as_bytes());
        mix(canonical_text.as_bytes());
        if let Some(prev) = optional_prev {
            mix(&[1]);
            mix(prev.as_bytes());
        } else {
            mix(&[0]);
        }
        Self(if h == 0 { 1 } else { h })
    }
}

/// Runtime lifecycle of the personal profile store (SPEC-V1 §8).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ProfileStateKind {
    Disabled,
    #[default]
    Volatile,
    Ready,
    Quarantined,
}

impl ProfileStateKind {
    pub const fn allows_projection(self) -> bool {
        matches!(self, Self::Volatile | Self::Ready)
    }

    pub const fn allows_write(self) -> bool {
        matches!(self, Self::Volatile | Self::Ready)
    }
}

/// Frozen scoring parameters per release version. Never mutated online.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ScoringParams {
    /// Cap `G` in `min(G, w * log1p(sum(evidence * 2^(-age/H))))`.
    pub cap_g: f64,
    /// Weight `w` in `min(G, w * log1p(sum(evidence * 2^(-age/H))))`.
    pub weight_w: f64,
    /// Half-life `H` in seconds.
    pub half_life_secs: f64,
    /// Maximum negative magnitude applied by manual demotion.
    pub max_demote_penalty: f64,
}

impl Default for ScoringParams {
    fn default() -> Self {
        Self {
            cap_g: 4.0,
            weight_w: 1.0,
            half_life_secs: 14.0 * 86_400.0,
            max_demote_penalty: 4.0,
        }
    }
}

/// Compute the SPEC-V1 §8 automatic score:
/// `min(G, w * log1p(sum(evidence * 2^(-age/H))))`.
/// Fail-closed on non-finite or non-positive inputs and clock rollbacks.
pub fn compute_auto_score(
    contributions: &[(f64, u64)],
    now_secs: u64,
    params: ScoringParams,
) -> f64 {
    if !params.cap_g.is_finite()
        || params.cap_g <= 0.0
        || !params.weight_w.is_finite()
        || params.weight_w <= 0.0
        || !params.half_life_secs.is_finite()
        || params.half_life_secs <= 0.0
    {
        return 0.0;
    }
    let mut decayed_sum = 0.0_f64;
    for &(evidence, ts) in contributions {
        if !evidence.is_finite() || evidence <= 0.0 {
            continue;
        }
        let age = now_secs.saturating_sub(ts) as f64;
        let factor = 2.0_f64.powf(-age / params.half_life_secs);
        if factor.is_finite() {
            decayed_sum += evidence * factor;
        }
    }
    if !decayed_sum.is_finite() || decayed_sum <= 0.0 {
        return 0.0;
    }
    let raw = params.weight_w * decayed_sum.ln_1p();
    if !raw.is_finite() || raw <= 0.0 {
        0.0
    } else {
        raw.min(params.cap_g)
    }
}

/// Compute bounded negative manual demotion penalty in `[-max_demote_penalty, 0.0]`.
pub fn compute_demotion_penalty(strength: u16, params: ScoringParams) -> f64 {
    if strength == 0 || !params.max_demote_penalty.is_finite() || params.max_demote_penalty <= 0.0 {
        return 0.0;
    }
    -(f64::from(strength) * 0.5).min(params.max_demote_penalty)
}

/// Errors produced by profile key validation, management, writing, or snapshot recovery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProfileError {
    InvalidKey,
    InvalidText,
    InternalTokenIdForbidden,
    SensitiveContent,
    ManualCapacityExceeded,
    AckRejected,
    StalePermissionEpoch,
    StaleDeletionWatermark,
    WriterClosed,
    Quarantined,
    RevokedCommit,
    PhraseTooLong,
}

/// Returns true if a string looks like an internal dictionary/package token ID rather than
/// a stable canonical key or surface text.
pub fn looks_like_internal_token_id(s: &str) -> bool {
    s.starts_with("tok#")
        || s.starts_with("pkg_tok:")
        || s.starts_with("__tok:")
        || s.starts_with("piece#")
}

/// Validate and normalize a canonical reading key (e.g. `"ni'hao"`).
pub fn normalize_reading_key(raw: &str) -> Result<String, ProfileError> {
    if raw.is_empty()
        || raw.len() > MAX_KEY_BYTES
        || raw.chars().count() > MAX_TEXT_CHARS
        || raw.chars().any(char::is_control)
    {
        return Err(ProfileError::InvalidKey);
    }
    if looks_like_internal_token_id(raw) {
        return Err(ProfileError::InternalTokenIdForbidden);
    }
    let mut out = String::with_capacity(raw.len());
    let mut prev_sep = true;
    for ch in raw.chars() {
        if ch == '\'' {
            if !prev_sep {
                out.push('\'');
                prev_sep = true;
            }
        } else if ch.is_ascii_alphanumeric() || matches!(ch, 'ü' | 'Ü' | '-' | '_') {
            for lc in ch.to_lowercase() {
                out.push(lc);
            }
            prev_sep = false;
        } else {
            return Err(ProfileError::InvalidKey);
        }
    }
    while out.ends_with('\'') {
        out.pop();
    }
    if out.is_empty() {
        return Err(ProfileError::InvalidKey);
    }
    Ok(out)
}

/// Validate and case-fold a Latin/English lookup key while preserving ASCII punctuation
/// allowed in English identifiers (such as `c++`, `wi-fi`, `node.js`).
pub fn fold_latin_key(raw: &str) -> Result<String, ProfileError> {
    if raw.is_empty()
        || raw.len() > MAX_KEY_BYTES
        || raw.chars().count() > MAX_TEXT_CHARS
        || raw.chars().any(char::is_control)
        || raw.chars().any(char::is_whitespace)
    {
        return Err(ProfileError::InvalidKey);
    }
    if looks_like_internal_token_id(raw) {
        return Err(ProfileError::InternalTokenIdForbidden);
    }
    if !raw.is_ascii() || !raw.bytes().any(|b| b.is_ascii_alphabetic()) {
        return Err(ProfileError::InvalidKey);
    }
    Ok(raw.to_ascii_lowercase())
}

/// Validate a canonical surface text.
pub fn validate_canonical_text(text: &str) -> Result<(), ProfileError> {
    if text.is_empty()
        || text.len() > MAX_TEXT_BYTES
        || text.chars().count() > MAX_TEXT_CHARS
        || text.chars().any(char::is_control)
    {
        return Err(ProfileError::InvalidText);
    }
    if looks_like_internal_token_id(text) {
        return Err(ProfileError::InternalTokenIdForbidden);
    }
    Ok(())
}

/// Language category of a manual record.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum LanguageTag {
    #[default]
    Chinese,
    English,
    Mixed,
    Symbol,
}

/// Explicit manual record action (SPEC-V1 §8). Pins never decay.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum ManualKind {
    Pin { order: u32 },
    Binding,
    Demote { strength: u16 },
    Phrase,
}

/// Explicit user-managed record separated strictly from automatic facts.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct ManualRecord {
    pub canonical_key: String,
    pub canonical_text: String,
    pub language: LanguageTag,
    pub layout: Option<String>,
    pub scope: ProfileScope,
    pub kind: ManualKind,
    pub stable_order: u64,
    pub deletion_epoch: Epoch,
}

/// Key uniquely addressing a manual record within the manual store.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ManualKey {
    pub scope: ProfileScope,
    pub canonical_key: String,
    pub canonical_text: String,
    pub kind_discriminant: u8,
    pub layout: Option<String>,
}

impl ManualKey {
    pub fn from_record(r: &ManualRecord) -> Self {
        let kind_discriminant = match r.kind {
            ManualKind::Pin { .. } => 0,
            ManualKind::Binding => 1,
            ManualKind::Demote { .. } => 2,
            ManualKind::Phrase => 3,
        };
        Self {
            scope: r.scope,
            canonical_key: r.canonical_key.clone(),
            canonical_text: r.canonical_text.clone(),
            kind_discriminant,
            layout: r.layout.clone(),
        }
    }
}

/// Kind of bounded automatic fact stored in the personal profile.
#[derive(
    Clone,
    Copy,
    Debug,
    Default,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    serde::Serialize,
    serde::Deserialize,
)]
pub enum AutoFactKind {
    #[default]
    Word = 0,
    Alias = 1,
    English = 2,
    Phrase = 3,
    Mixed = 4,
}

/// Single-source origin identity so near-domain and global never double-count.
#[derive(
    Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash, serde::Serialize, serde::Deserialize,
)]
pub enum SourceOrigin {
    Commit(CommitId),
    StableHash(u64),
}

/// Single reversible contribution still inside the 2,048-commit recent window.
#[derive(Clone, Copy, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct RecentEvidence {
    pub commit: CommitId,
    pub delta: f64,
    pub time_secs: u64,
    pub epoch: Epoch,
    pub session_id: u64,
}

/// Bounded automatic fact stored with stable keys.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct AutoFact {
    pub id: FactId,
    pub canonical_key: String,
    pub canonical_text: String,
    pub kind: AutoFactKind,
    pub scope: ProfileScope,
    pub optional_prev: Option<String>,
    /// Folded evidence from commits that aged past the 2,048-commit reversible window.
    pub folded_evidence: f64,
    /// Time anchor (seconds) for `folded_evidence`.
    pub folded_time_secs: u64,
    /// Distinct session IDs retained from folded commits.
    pub folded_sessions: BTreeSet<u64>,
    /// Per-commit reversible evidence still in the recent window.
    pub recent_evidence: Vec<RecentEvidence>,
    pub count: u32,
    pub last_bucket: u64,
    pub sessions: BTreeSet<u64>,
    pub explicit_reselect: bool,
    pub source_origin: SourceOrigin,
    /// Deletion epoch active when this fact was last confirmed/created.
    pub deletion_epoch: Epoch,
    /// Whether the fact has met cross-session / confirmation promotion thresholds.
    pub promoted: bool,
}

impl AutoFact {
    /// Collect all positive `(evidence, time_secs)` contributions for scoring.
    pub fn contributions(&self) -> Vec<(f64, u64)> {
        let mut out = Vec::with_capacity(self.recent_evidence.len() + 1);
        if self.folded_evidence.is_finite() && self.folded_evidence > 0.0 {
            out.push((self.folded_evidence, self.folded_time_secs));
        }
        for e in &self.recent_evidence {
            if e.delta.is_finite() && e.delta > 0.0 {
                out.push((e.delta, e.time_secs));
            }
        }
        out
    }

    /// Recompute `sessions` from `folded_sessions` union active `recent_evidence`.
    pub fn rebuild_sessions(&mut self) {
        self.sessions.clear();
        for &sid in &self.folded_sessions {
            if self.sessions.len() >= MAX_SESSIONS_PER_FACT {
                break;
            }
            self.sessions.insert(sid);
        }
        for e in &self.recent_evidence {
            if self.sessions.len() >= MAX_SESSIONS_PER_FACT {
                break;
            }
            self.sessions.insert(e.session_id);
        }
    }

    /// Current automatic score using SPEC-V1 §8 formula.
    pub fn auto_score(&self, now_secs: u64, params: ScoringParams) -> f64 {
        if !self.promoted {
            return 0.0;
        }
        compute_auto_score(&self.contributions(), now_secs, params)
    }

    /// Whether this fact is eligible for active exposure in lookups.
    pub fn is_active(&self) -> bool {
        self.promoted && (self.folded_evidence > 0.0 || !self.recent_evidence.is_empty())
    }

    fn utility(&self, now_secs: u64, params: ScoringParams) -> f64 {
        let raw = compute_auto_score(&self.contributions(), now_secs, params);
        let boost = if self.promoted { 1.0 } else { 0.1 };
        raw * boost + (self.count as f64) * 1e-6
    }

    fn update_promoted(&mut self) {
        self.promoted = match self.kind {
            AutoFactKind::Phrase => {
                self.count >= MIN_PHRASE_CONFIRMATIONS
                    && self.sessions.len() >= MIN_PHRASE_SESSIONS
                    && visible(&self.canonical_text) <= MAX_PHRASE_VISIBLE_CHARS
            }
            AutoFactKind::Word
            | AutoFactKind::Alias
            | AutoFactKind::English
            | AutoFactKind::Mixed => {
                self.explicit_reselect || self.sessions.len() >= MIN_AUTO_PROMOTE_SESSIONS
            }
        };
    }
}

/// Entry inside the recent reversible contribution ledger:
/// `commitId -> [(factId, signedDelta, time, epoch, parents)]`.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct ContributionRecord {
    pub fact_id: FactId,
    pub signed_delta: f64,
    pub time_secs: u64,
    pub epoch: Epoch,
    pub parents: Vec<CommitId>,
}

/// Tombstones and monotonic durable deletion watermark (SPEC-V1 §8).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DeletionTombstones {
    pub revoked_commits: BTreeSet<CommitId>,
    pub deleted_words: BTreeMap<(ProfileScope, String), Epoch>,
    pub deleted_scopes: BTreeMap<ProfileScope, Epoch>,
    pub clear_watermark: Epoch,
    pub watermark: Epoch,
}

impl DeletionTombstones {
    /// Merge another tombstone set monotonically; watermarks never move backwards.
    pub fn merge(&mut self, other: &Self) {
        self.watermark = Epoch(self.watermark.0.max(other.watermark.0));
        self.clear_watermark = Epoch(self.clear_watermark.0.max(other.clear_watermark.0));
        self.revoked_commits
            .extend(other.revoked_commits.iter().copied());
        for (k, &v) in &other.deleted_words {
            self.deleted_words
                .entry(k.clone())
                .and_modify(|e| e.0 = e.0.max(v.0))
                .or_insert(v);
        }
        for (&k, &v) in &other.deleted_scopes {
            self.deleted_scopes
                .entry(k)
                .and_modify(|e| e.0 = e.0.max(v.0))
                .or_insert(v);
        }
    }

    pub fn is_commit_revoked(&self, commit: CommitId) -> bool {
        self.revoked_commits.contains(&commit)
    }

    pub fn is_fact_tombstoned(&self, fact: &AutoFact) -> bool {
        if self.clear_watermark.0 > 0 && fact.deletion_epoch <= self.clear_watermark {
            return true;
        }
        if self
            .deleted_scopes
            .get(&fact.scope)
            .is_some_and(|&w| fact.deletion_epoch <= w)
        {
            return true;
        }
        if self
            .deleted_words
            .get(&(fact.scope, fact.canonical_text.clone()))
            .is_some_and(|&w| fact.deletion_epoch <= w)
        {
            return true;
        }
        if fact.folded_evidence <= 0.0
            && !fact.recent_evidence.is_empty()
            && fact
                .recent_evidence
                .iter()
                .all(|e| self.revoked_commits.contains(&e.commit))
        {
            return true;
        }
        false
    }
}

/// Combined score breakdown returned by [`ProfileView::score_candidate`].
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct ProfileScore {
    /// Manual pin order (smaller = higher priority). Pins never decay.
    pub pin_order: Option<u32>,
    /// True if explicitly bound by user for this exact key.
    pub manual_binding: bool,
    /// True if present as an explicit manual phrase.
    pub manual_phrase: bool,
    /// Bounded automatic score in `[0.0, G]` after single-source domain/global dedup.
    pub auto_score: f64,
    /// Bounded negative manual demotion penalty in `[-max_demote_penalty, 0.0]`.
    pub demotion_penalty: f64,
    /// Net additive score (`auto_score + demotion_penalty`).
    pub net_score: f64,
}

/// Single lookup hit returned from exact/prefix/Latin profile queries.
#[derive(Clone, Debug, PartialEq)]
pub struct ProfileHit {
    pub canonical_key: String,
    pub canonical_text: String,
    pub scope: ProfileScope,
    pub is_manual: bool,
    pub auto_kind: Option<AutoFactKind>,
    pub score: ProfileScore,
}

/// Read-only view trait implemented by immutable [`ProfileSnapshot`].
pub trait ProfileView {
    fn scope(&self) -> ProfileScope;
    fn revision(&self) -> Revision;
    fn permission_epoch(&self) -> Epoch;
    fn deletion_watermark(&self) -> Epoch;
    fn is_empty(&self) -> bool;
    fn is_authorized(&self) -> bool;
    fn lookup_exact_reading(&self, reading: &str, now_secs: u64) -> Vec<ProfileHit>;
    fn lookup_prefix_reading(&self, prefix: &str, now_secs: u64, limit: usize) -> Vec<ProfileHit>;
    fn lookup_folded_latin(
        &self,
        latin_prefix: &str,
        now_secs: u64,
        limit: usize,
    ) -> Vec<ProfileHit>;
    fn lookup_manual(&self, canonical_key: &str) -> Vec<ManualRecord>;
    fn score_candidate(
        &self,
        canonical_key: &str,
        canonical_text: &str,
        now_secs: u64,
    ) -> ProfileScore;
}

/// Immutable indexed snapshot backing an authorized [`ProfileSnapshot`].
#[derive(Clone, Debug)]
struct SnapshotData {
    compact: BTreeMap<(ProfileScope, String), BTreeSet<String>>,
    scoring: ScoringParams,
    /// Manual records partitioned by `(scope, canonical_key)`.
    manual_by_key: BTreeMap<(ProfileScope, String), Vec<ManualRecord>>,
    /// Automatic non-English reading facts partitioned by `(scope, canonical_key)`.
    auto_by_reading: BTreeMap<(ProfileScope, String), Vec<AutoFact>>,
    /// Automatic English / Latin facts partitioned by `(scope, folded_latin_key)`.
    auto_by_latin: BTreeMap<(ProfileScope, String), Vec<AutoFact>>,
}

// Alias preferences, mixed spans and conditional facts need separate evidence.
// Never let them contribute through a homonymous ordinary word.
fn ordinary_fact(f: &AutoFact) -> bool {
    f.optional_prev.is_none()
        && match f.kind {
            AutoFactKind::Word | AutoFactKind::Phrase => !f.canonical_text.is_ascii(),
            AutoFactKind::English => f.canonical_key.eq_ignore_ascii_case(&f.canonical_text),
            AutoFactKind::Alias | AutoFactKind::Mixed => false,
        }
}

impl SnapshotData {
    fn visible_scopes(scope: ProfileScope) -> Vec<ProfileScope> {
        match scope {
            ProfileScope::Global => vec![ProfileScope::Global],
            ProfileScope::Domain(id) => vec![ProfileScope::Domain(id), ProfileScope::Global],
        }
    }

    fn manual_for_key(&self, scope: ProfileScope, key: &str) -> Vec<ManualRecord> {
        let mut out = Vec::new();
        for s in Self::visible_scopes(scope) {
            if let Some(records) = self.manual_by_key.get(&(s, key.to_owned())) {
                out.extend(records.iter().cloned());
            }
        }
        out.sort_by_key(|r| {
            let pin_rank = match r.kind {
                ManualKind::Pin { order } => (0u8, order),
                ManualKind::Binding => (1u8, 0),
                ManualKind::Phrase => (2u8, 0),
                ManualKind::Demote { .. } => (3u8, 0),
            };
            (pin_rank, r.stable_order, r.canonical_text.clone())
        });
        out
    }

    /// Fuse each eligible (key, surface) once. Deduplicate commits within
    /// each scope before decay, then take max(domain, global) per surface.
    /// A layout-bound record cannot authorize or penalize a generic reading.
    fn scores_for_key(
        &self,
        scope: ProfileScope,
        key: &str,
        now: u64,
        ordinary: bool,
        include: impl Fn(&str) -> bool,
    ) -> BTreeMap<&str, ProfileScore> {
        #[derive(Default)]
        struct EvidenceSum {
            seen: BTreeSet<CommitId>,
            contributions: Vec<(f64, u64)>,
        }

        let mut scores = BTreeMap::<&str, ProfileScore>::new();
        for s in Self::visible_scopes(scope) {
            let probe = (s, key.to_owned());
            if let Some(records) = self.manual_by_key.get(&probe) {
                for r in records {
                    if r.layout.is_some() || !include(&r.canonical_text) {
                        continue;
                    }
                    let score = scores.entry(&r.canonical_text).or_default();
                    match r.kind {
                        ManualKind::Pin { order } => {
                            score.pin_order = Some(score.pin_order.map_or(order, |n| n.min(order)));
                        }
                        ManualKind::Binding => score.manual_binding = true,
                        ManualKind::Phrase => score.manual_phrase = true,
                        ManualKind::Demote { strength } => {
                            score.demotion_penalty = score
                                .demotion_penalty
                                .min(compute_demotion_penalty(strength, self.scoring));
                        }
                    }
                }
            }
            let mut sums = BTreeMap::<&str, EvidenceSum>::new();
            for map in [&self.auto_by_reading, &self.auto_by_latin] {
                let Some(facts) = map.get(&probe) else {
                    continue;
                };
                for f in facts {
                    if !f.is_active()
                        || !include(&f.canonical_text)
                        || ordinary && !ordinary_fact(f)
                    {
                        continue;
                    }
                    let sum = sums.entry(&f.canonical_text).or_default();
                    if f.folded_evidence > 0.0 {
                        sum.contributions
                            .push((f.folded_evidence, f.folded_time_secs));
                    }
                    for e in &f.recent_evidence {
                        if sum.seen.insert(e.commit) {
                            sum.contributions.push((e.delta, e.time_secs));
                        }
                    }
                }
            }
            for (text, sum) in sums {
                let score = scores.entry(text).or_default();
                score.auto_score =
                    score
                        .auto_score
                        .max(compute_auto_score(&sum.contributions, now, self.scoring));
            }
        }
        for score in scores.values_mut() {
            score.net_score = score.auto_score + score.demotion_penalty;
        }
        scores
    }

    fn collect_hits_for_exact_key(
        &self,
        scope: ProfileScope,
        key: &str,
        latin: bool,
        now_secs: u64,
    ) -> Vec<ProfileHit> {
        let mut seen: BTreeMap<String, (ProfileScope, bool, Option<AutoFactKind>)> =
            BTreeMap::new();
        for s in Self::visible_scopes(scope) {
            if let Some(records) = self.manual_by_key.get(&(s, key.to_owned())) {
                for r in records {
                    if latin
                        && r.language != LanguageTag::English
                        && r.language != LanguageTag::Mixed
                    {
                        continue;
                    }
                    if r.layout.is_some() || matches!(r.kind, ManualKind::Demote { .. }) {
                        continue;
                    }
                    seen.entry(r.canonical_text.clone())
                        .and_modify(|e| e.1 = true)
                        .or_insert((s, true, None));
                }
            }
            let map = if latin {
                &self.auto_by_latin
            } else {
                &self.auto_by_reading
            };
            if let Some(facts) = map.get(&(s, key.to_owned())) {
                for f in facts {
                    if !f.is_active() {
                        continue;
                    }
                    seen.entry(f.canonical_text.clone())
                        .and_modify(|e| {
                            if e.2.is_none() {
                                e.2 = Some(f.kind);
                            }
                        })
                        .or_insert((s, false, Some(f.kind)));
                }
            }
        }
        let scores =
            self.scores_for_key(scope, key, now_secs, false, |text| seen.contains_key(text));
        let mut hits: Vec<ProfileHit> = seen
            .into_iter()
            .map(|(text, (hit_scope, is_manual, auto_kind))| {
                let score = scores[text.as_str()];
                ProfileHit {
                    canonical_key: key.to_owned(),
                    canonical_text: text,
                    scope: hit_scope,
                    is_manual,
                    auto_kind,
                    score,
                }
            })
            .collect();
        sort_hits(&mut hits);
        hits
    }

    fn collect_prefix_hits(
        &self,
        scope: ProfileScope,
        prefix: &str,
        latin: bool,
        now_secs: u64,
        limit: usize,
    ) -> Vec<ProfileHit> {
        if limit == 0 || prefix.is_empty() {
            return Vec::new();
        }
        let mut keys = BTreeSet::new();
        let prefix_owned = prefix.to_owned();
        for s in Self::visible_scopes(scope) {
            for ((ms, k), records) in self.manual_by_key.range((s, prefix_owned.clone())..) {
                if *ms != s || !k.starts_with(prefix) {
                    break;
                }
                if latin
                    && !records
                        .iter()
                        .any(|r| matches!(r.language, LanguageTag::English | LanguageTag::Mixed))
                {
                    continue;
                }
                keys.insert(k.clone());
            }
            let map = if latin {
                &self.auto_by_latin
            } else {
                &self.auto_by_reading
            };
            for ((fs, k), _) in map.range((s, prefix_owned.clone())..) {
                if *fs != s || !k.starts_with(prefix) {
                    break;
                }
                keys.insert(k.clone());
            }
        }
        let mut out = Vec::new();
        for k in keys {
            out.extend(self.collect_hits_for_exact_key(scope, &k, latin, now_secs));
        }
        sort_hits(&mut out);
        out.truncate(limit);
        out
    }
}

fn sort_hits(hits: &mut [ProfileHit]) {
    hits.sort_by(|a, b| {
        let a_pin = a.score.pin_order.unwrap_or(u32::MAX);
        let b_pin = b.score.pin_order.unwrap_or(u32::MAX);
        (a.score.pin_order.is_none(), a_pin)
            .cmp(&(b.score.pin_order.is_none(), b_pin))
            .then_with(|| (!a.score.manual_binding).cmp(&(!b.score.manual_binding)))
            .then_with(|| b.score.net_score.total_cmp(&a.score.net_score))
            .then_with(|| a.canonical_key.cmp(&b.canonical_key))
            .then_with(|| a.canonical_text.cmp(&b.canonical_text))
    });
}

/// Concrete read-only immutable profile snapshot implementing [`ProfileView`].
///
/// When unauthorized, `Unknown`, or `Private`, `data` and `index_handle` are both `None`,
/// so no private record is ever retrieved or stored inside the snapshot.
pub struct ProfileSnapshot {
    scope: ProfileScope,
    revision: Revision,
    permission_epoch: Epoch,
    deletion_watermark: Epoch,
    index_handle: Option<ProfileIndex>,
    data: Option<Arc<SnapshotData>>,
}

impl Clone for ProfileSnapshot {
    fn clone(&self) -> Self {
        Self {
            scope: self.scope,
            revision: self.revision,
            permission_epoch: self.permission_epoch,
            deletion_watermark: self.deletion_watermark,
            index_handle: self
                .index_handle
                .as_ref()
                .map(|h| ProfileIndex { id: h.id }),
            data: self.data.clone(),
        }
    }
}

impl std::fmt::Debug for ProfileSnapshot {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ProfileSnapshot")
            .field("scope", &self.scope)
            .field("revision", &self.revision)
            .field("permission_epoch", &self.permission_epoch)
            .field("deletion_watermark", &self.deletion_watermark)
            .field("authorized", &self.index_handle.is_some())
            .finish()
    }
}

impl ProfileSnapshot {
    /// Compact spelling is only an index into stored readings. The solver
    /// checks each stored syllable against the typed boundaries and assets.
    pub(super) fn exact_keys(&self, raw: &str) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        let Some(data) = &self.data else { return keys };
        let compact = raw.to_ascii_lowercase().replace('\'', "");
        for scope in SnapshotData::visible_scopes(self.scope) {
            if let Some(found) = data.compact.get(&(scope, compact.clone())) {
                keys.extend(found.iter().cloned());
            }
        }
        keys
    }

    /// Double pinyin: intersect only prefixes present in the authorized
    /// reading index. Never enumerate the product of ambiguous pair mappings.
    pub(super) fn reading_keys(&self, rows: &[Vec<&str>]) -> BTreeSet<String> {
        let mut keys = BTreeSet::new();
        let Some(data) = &self.data else { return keys };
        for scope in SnapshotData::visible_scopes(self.scope) {
            let mut prefixes = vec![String::new()];
            for (i, row) in rows.iter().enumerate() {
                let mut next = Vec::new();
                for prefix in prefixes {
                    for syllable in row {
                        let mut key = format!("{prefix}{syllable}");
                        if i + 1 == rows.len() {
                            let probe = (scope, key);
                            if data.manual_by_key.contains_key(&probe)
                                || data.auto_by_reading.contains_key(&probe)
                            {
                                keys.insert(probe.1);
                            }
                        } else {
                            key.push('\'');
                            let matches = |(s, k): &(ProfileScope, String)| {
                                *s == scope && k.starts_with(&key)
                            };
                            let probe = (scope, key.clone());
                            if data
                                .manual_by_key
                                .range(probe.clone()..)
                                .next()
                                .is_some_and(|(k, _)| matches(k))
                                || data
                                    .auto_by_reading
                                    .range(probe..)
                                    .next()
                                    .is_some_and(|(k, _)| matches(k))
                            {
                                next.push(key);
                            }
                        }
                    }
                }
                prefixes = next;
                if prefixes.is_empty() {
                    break;
                }
            }
        }
        keys
    }

    /// One adjustment per (reading, surface), including demotion-only
    /// records. Filter by eligibility before fusing manual and automatic data.
    pub(super) fn ordinary_scores(&self, key: &str, now: u64) -> BTreeMap<&str, ProfileScore> {
        let Some(data) = &self.data else {
            return BTreeMap::new();
        };
        data.scores_for_key(self.scope, key, now, true, |_| true)
    }

    /// Construct a strictly empty snapshot with no backing data or index handle.
    pub fn empty(
        scope: ProfileScope,
        revision: Revision,
        permission_epoch: Epoch,
        deletion_watermark: Epoch,
    ) -> Self {
        Self {
            scope,
            revision,
            permission_epoch,
            deletion_watermark,
            index_handle: None,
            data: None,
        }
    }

    /// Project this snapshot onto the frozen V1 contract [`super::ProfileView`].
    /// Unauthorized / `Unknown` / `Private` snapshots expose `index: None`.
    pub fn contract_view(&self) -> ContractProfileView<'_> {
        ContractProfileView {
            scope: self.scope.to_v1_scope(),
            revision: self.revision,
            permission_epoch: self.permission_epoch,
            index: self.index_handle.as_ref(),
        }
    }

    /// Verify whether this snapshot is still valid against live revocation/deletion epochs.
    pub const fn is_valid_for(
        &self,
        live_permission_epoch: Epoch,
        live_deletion_watermark: Epoch,
    ) -> bool {
        self.permission_epoch.0 >= live_permission_epoch.0
            && self.deletion_watermark.0 >= live_deletion_watermark.0
    }
}

impl ProfileView for ProfileSnapshot {
    fn scope(&self) -> ProfileScope {
        self.scope
    }

    fn revision(&self) -> Revision {
        self.revision
    }

    fn permission_epoch(&self) -> Epoch {
        self.permission_epoch
    }

    fn deletion_watermark(&self) -> Epoch {
        self.deletion_watermark
    }

    fn is_empty(&self) -> bool {
        let Some(data) = &self.data else {
            return true;
        };
        for s in SnapshotData::visible_scopes(self.scope) {
            if data
                .manual_by_key
                .range((s, String::new())..)
                .next()
                .is_some_and(|((ms, _), _)| *ms == s)
            {
                return false;
            }
            if data
                .auto_by_reading
                .range((s, String::new())..)
                .next()
                .is_some_and(|((fs, _), _)| *fs == s)
            {
                return false;
            }
            if data
                .auto_by_latin
                .range((s, String::new())..)
                .next()
                .is_some_and(|((fs, _), _)| *fs == s)
            {
                return false;
            }
        }
        true
    }

    fn is_authorized(&self) -> bool {
        self.data.is_some() && self.index_handle.is_some()
    }

    fn lookup_exact_reading(&self, reading: &str, now_secs: u64) -> Vec<ProfileHit> {
        let Some(data) = &self.data else {
            return Vec::new();
        };
        let Ok(key) = normalize_reading_key(reading) else {
            return Vec::new();
        };
        data.collect_hits_for_exact_key(self.scope, &key, false, now_secs)
    }

    fn lookup_prefix_reading(&self, prefix: &str, now_secs: u64, limit: usize) -> Vec<ProfileHit> {
        let Some(data) = &self.data else {
            return Vec::new();
        };
        let Ok(key) = normalize_reading_key(prefix) else {
            return Vec::new();
        };
        data.collect_prefix_hits(self.scope, &key, false, now_secs, limit)
    }

    fn lookup_folded_latin(
        &self,
        latin_prefix: &str,
        now_secs: u64,
        limit: usize,
    ) -> Vec<ProfileHit> {
        let Some(data) = &self.data else {
            return Vec::new();
        };
        let Ok(key) = fold_latin_key(latin_prefix) else {
            return Vec::new();
        };
        data.collect_prefix_hits(self.scope, &key, true, now_secs, limit)
    }

    fn lookup_manual(&self, canonical_key: &str) -> Vec<ManualRecord> {
        let Some(data) = &self.data else {
            return Vec::new();
        };
        let key = normalize_reading_key(canonical_key)
            .or_else(|_| fold_latin_key(canonical_key))
            .unwrap_or_default();
        if key.is_empty() {
            return Vec::new();
        }
        data.manual_for_key(self.scope, &key)
    }

    fn score_candidate(
        &self,
        canonical_key: &str,
        canonical_text: &str,
        now_secs: u64,
    ) -> ProfileScore {
        let Some(data) = &self.data else {
            return ProfileScore::default();
        };
        let key = normalize_reading_key(canonical_key)
            .or_else(|_| fold_latin_key(canonical_key))
            .unwrap_or_default();
        if key.is_empty() {
            return ProfileScore::default();
        }
        data.scores_for_key(self.scope, &key, now_secs, false, |text| {
            text == canonical_text
        })
        .get(canonical_text)
        .copied()
        .unwrap_or_default()
    }
}

/// Metadata supplied alongside a verified [`AppliedBatch`] when confirming learning.
#[derive(Clone, Debug)]
pub struct ConfirmContext {
    /// Legacy caller hint. The selected action in the verified batch is the
    /// sole source of the key used for confirmation.
    pub canonical_key: String,
    pub session_id: u64,
    pub timestamp_secs: u64,
    pub evidence_weight: f64,
    pub kind: AutoFactKind,
    pub optional_prev: Option<String>,
    /// Parent commit IDs when constructing a dependent phrase.
    pub parents: Vec<CommitId>,
    /// True for explicit selection/reselection; false for weak space confirmation.
    pub explicit_selection: bool,
    /// True for Enter confirming a permitted whole English word.
    pub is_enter_english: bool,
    /// True for automatic flush, raw URL/path, shortcut, or command (never learned).
    pub is_auto_flush_or_cmd: bool,
}

impl ConfirmContext {
    pub fn explicit_word(
        canonical_key: impl Into<String>,
        session_id: u64,
        timestamp_secs: u64,
    ) -> Self {
        Self {
            canonical_key: canonical_key.into(),
            session_id,
            timestamp_secs,
            evidence_weight: 1.0,
            kind: AutoFactKind::Word,
            optional_prev: None,
            parents: Vec::new(),
            explicit_selection: true,
            is_enter_english: false,
            is_auto_flush_or_cmd: false,
        }
    }

    pub fn constructed_phrase(
        canonical_key: impl Into<String>,
        session_id: u64,
        timestamp_secs: u64,
        parents: Vec<CommitId>,
    ) -> Self {
        Self {
            canonical_key: canonical_key.into(),
            session_id,
            timestamp_secs,
            evidence_weight: 1.0,
            kind: AutoFactKind::Phrase,
            optional_prev: None,
            parents,
            explicit_selection: true,
            is_enter_english: false,
            is_auto_flush_or_cmd: false,
        }
    }
}

/// Result of applying a verified [`AppliedBatch`] to [`ProfileWriter`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ApplyOutcome {
    pub revision: Revision,
    pub applied_facts: usize,
    pub skipped_policy: usize,
    pub evicted_auto: usize,
    pub folded_commits: usize,
}

/// Result of exact `commitId` revocation (including dependent phrase cascade).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RevokeReport {
    pub revision: Revision,
    pub revoked_commits: Vec<CommitId>,
    pub affected_facts: usize,
    pub removed_facts: usize,
}

/// Durable receipt for word, scope, or full deletion.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DeletionReceipt {
    pub revision: Revision,
    pub deletion_watermark: Epoch,
    pub purged_facts: usize,
    pub purged_commits: usize,
}

/// Durable receipt for permission revocation barrier advancement.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RevocationReceipt {
    pub revision: Revision,
    pub permission_epoch: Epoch,
}

/// Serializable/portable durable snapshot of profile state for backup/restore checks.
#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DurableProfileBackup {
    pub profile_id: ProfileId,
    pub revision: Revision,
    pub permission_epoch: Epoch,
    pub deletion_watermark: Epoch,
    pub manual_records: Vec<ManualRecord>,
    pub auto_facts: Vec<AutoFact>,
    pub recent_commits: BTreeMap<CommitId, Vec<ContributionRecord>>,
    pub recent_order: Vec<CommitId>,
    pub tombstones: DeletionTombstones,
}

/// Single-writer personal profile store & writer (SPEC-V1 §8).
///
/// Enforces:
/// * Only verified [`AppliedBatch`] confirmed through Stage 1 [`super::confirm`] may mutate
///   automatic facts.
/// * Permission-gated projection returns empty views directly with 0 internal storage probes
///   when `Unknown`, `Private`, unauthorized, revoked, disabled, or quarantined.
/// * Exact `commitId` undo with transitive dependent-phrase cascade.
/// * Monotonic deletion watermark + tombstones blocking backup/older-snapshot resurrection.
/// * Bounded 2,048 recent commits + 10,000 auto lexemes (never evicting manual records).
pub struct ProfileWriter {
    profile_id: ProfileId,
    bound_scope: ProfileScope,
    ack_gate: AckGate,
    grant: Grant,
    state_kind: ProfileStateKind,
    revision: Revision,
    permission_epoch: Epoch,
    scoring: ScoringParams,
    manual: BTreeMap<ManualKey, ManualRecord>,
    next_manual_order: u64,
    auto_facts: BTreeMap<FactId, AutoFact>,
    recent_commits: BTreeMap<CommitId, Vec<ContributionRecord>>,
    recent_order: VecDeque<CommitId>,
    tombstones: DeletionTombstones,
    cached_data: Arc<SnapshotData>,
    /// Counts how many times internal snapshot data was accessed during `project()`.
    /// Used to assert strictly 0 lookups under `Unknown` / `Private` / unauthorized states.
    storage_probes: AtomicU64,
}

impl ProfileWriter {
    pub fn new(stamp: &InputStamp) -> Self {
        Self::with_params(stamp, ScoringParams::default(), ProfileStateKind::Ready)
    }

    pub fn with_params(
        stamp: &InputStamp,
        scoring: ScoringParams,
        state_kind: ProfileStateKind,
    ) -> Self {
        let tombstones = DeletionTombstones {
            watermark: stamp.deletion,
            ..Default::default()
        };
        let cached_data = Arc::new(SnapshotData {
            compact: Default::default(),
            scoring,
            manual_by_key: BTreeMap::new(),
            auto_by_reading: BTreeMap::new(),
            auto_by_latin: BTreeMap::new(),
        });
        Self {
            profile_id: stamp.profile,
            bound_scope: ProfileScope::from_v1_scope(stamp.scope),
            ack_gate: AckGate::new(stamp),
            grant: stamp.grant,
            state_kind,
            revision: Revision(0),
            permission_epoch: stamp.grant.epoch,
            scoring,
            manual: BTreeMap::new(),
            next_manual_order: 1,
            auto_facts: BTreeMap::new(),
            recent_commits: BTreeMap::new(),
            recent_order: VecDeque::new(),
            tombstones,
            cached_data,
            storage_probes: AtomicU64::new(0),
        }
    }

    pub fn profile_id(&self) -> ProfileId {
        self.profile_id
    }

    pub fn revision(&self) -> Revision {
        self.revision
    }

    pub fn permission_epoch(&self) -> Epoch {
        self.permission_epoch
    }

    pub fn deletion_watermark(&self) -> Epoch {
        self.tombstones.watermark
    }

    pub fn state_kind(&self) -> ProfileStateKind {
        self.state_kind
    }

    pub fn set_state_kind(&mut self, kind: ProfileStateKind) {
        self.state_kind = kind;
    }

    pub fn scoring_params(&self) -> ScoringParams {
        self.scoring
    }

    pub fn auto_fact_count(&self) -> usize {
        self.auto_facts.len()
    }

    pub fn manual_record_count(&self) -> usize {
        self.manual.len()
    }

    pub fn recent_commit_count(&self) -> usize {
        self.recent_commits.len()
    }

    pub fn tombstones(&self) -> &DeletionTombstones {
        &self.tombstones
    }

    /// Number of internal storage probes performed by authorized `project()` calls.
    /// Unauthorized / `Unknown` / `Private` projections MUST NOT increment this counter.
    pub fn storage_probes(&self) -> u64 {
        self.storage_probes.load(Ordering::Acquire)
    }

    /// Reset the Stage 1 ACK gate for a new session stamp on the same writer without
    /// ever moving `permission_epoch` or `deletion_watermark` backwards.
    pub fn rebind_session_gate(&mut self, stamp: &InputStamp) -> Result<(), ProfileError> {
        if stamp.grant.epoch < self.permission_epoch {
            return Err(ProfileError::StalePermissionEpoch);
        }
        if stamp.deletion < self.tombstones.watermark {
            return Err(ProfileError::StaleDeletionWatermark);
        }
        self.permission_epoch = stamp.grant.epoch;
        self.tombstones.watermark = stamp.deletion;
        self.bound_scope = ProfileScope::from_v1_scope(stamp.scope);
        self.grant = stamp.grant;
        self.ack_gate = AckGate::new(stamp);
        Ok(())
    }

    /// Permission-gated immutable view projection (SPEC-V1 §8).
    ///
    /// When `privacy` is `Unknown` or `Private`, OR `!grant.personal`, OR
    /// `grant.epoch < self.permission_epoch`, OR store is `Disabled`/`Quarantined`,
    /// returns an empty [`ProfileSnapshot`] directly without probing internal storage.
    pub fn project(
        &self,
        scope: ProfileScope,
        grant: Grant,
        privacy: PrivacyState,
    ) -> ProfileSnapshot {
        if privacy.is_restricted()
            || !grant.personal
            || grant.epoch < self.permission_epoch
            || !self.state_kind.allows_projection()
        {
            return ProfileSnapshot::empty(
                scope,
                self.revision,
                self.permission_epoch,
                self.tombstones.watermark,
            );
        }
        // Only authorized Normal projections touch internal storage.
        self.storage_probes.fetch_add(1, Ordering::AcqRel);
        ProfileSnapshot {
            scope,
            revision: self.revision,
            permission_epoch: self.permission_epoch,
            deletion_watermark: self.tombstones.watermark,
            index_handle: Some(ProfileIndex {
                id: self.profile_id,
            }),
            data: Some(Arc::clone(&self.cached_data)),
        }
    }

    /// Apply ONLY a Stage 1 verified [`AppliedBatch`] confirmed via [`super::confirm`].
    pub fn apply_confirmed(
        &mut self,
        checked: AppliedBatch,
        ctx: ConfirmContext,
    ) -> Result<ApplyOutcome, ProfileError> {
        if self.state_kind == ProfileStateKind::Quarantined {
            return Err(ProfileError::Quarantined);
        }
        if !self.state_kind.allows_write() {
            return Err(ProfileError::WriterClosed);
        }
        if checked.receipt().epoch < self.permission_epoch {
            return Err(ProfileError::StalePermissionEpoch);
        }
        let batch_epoch = checked.receipt().epoch;
        let deltas =
            confirm(&mut self.ack_gate, checked).map_err(|_: Reject| ProfileError::AckRejected)?;

        if ctx.is_auto_flush_or_cmd {
            return Ok(ApplyOutcome {
                revision: self.revision,
                applied_facts: 0,
                skipped_policy: deltas.len(),
                evicted_auto: 0,
                folded_commits: 0,
            });
        }
        if !ctx.evidence_weight.is_finite() || ctx.evidence_weight <= 0.0 {
            return Ok(ApplyOutcome {
                revision: self.revision,
                applied_facts: 0,
                skipped_policy: deltas.len(),
                evicted_auto: 0,
                folded_commits: 0,
            });
        }

        let writer_scope = self.bound_scope;

        let mut applied_facts = 0usize;
        let mut skipped_policy = 0usize;
        let mut folded_commits = 0usize;
        let mut evicted_auto = 0usize;

        for delta in deltas {
            if self.tombstones.is_commit_revoked(delta.commit) {
                return Err(ProfileError::RevokedCommit);
            }
            if !delta.policy.learns() {
                skipped_policy += 1;
                continue;
            }
            let canonical_text = delta.canonical.as_ref();
            validate_canonical_text(canonical_text)?;
            if is_sensitive(canonical_text) || is_sensitive(&delta.canonical_key) {
                return Err(ProfileError::SensitiveContent);
            }

            // Determine effective kind and normalized canonical key.
            let (kind, canonical_key) = match delta.policy {
                LearnPolicy::EnglishExplicit => {
                    if !ctx.explicit_selection && !ctx.is_enter_english {
                        skipped_policy += 1;
                        continue;
                    }
                    if ctx.is_enter_english && canonical_text.contains(char::is_whitespace) {
                        skipped_policy += 1;
                        continue;
                    }
                    let folded = fold_latin_key(&delta.canonical_key)?;
                    (AutoFactKind::English, folded)
                }
                LearnPolicy::MixedExplicit => {
                    if !ctx.explicit_selection {
                        skipped_policy += 1;
                        continue;
                    }
                    let key = normalize_reading_key(&delta.canonical_key)?;
                    (AutoFactKind::Mixed, key)
                }
                LearnPolicy::Chinese => {
                    let kind = if delta.composed || ctx.kind == AutoFactKind::Phrase {
                        AutoFactKind::Phrase
                    } else {
                        AutoFactKind::Word
                    };
                    if kind == AutoFactKind::Phrase
                        && visible(canonical_text) > MAX_PHRASE_VISIBLE_CHARS
                    {
                        return Err(ProfileError::PhraseTooLong);
                    }
                    let key = normalize_reading_key(&delta.canonical_key)?;
                    (kind, key)
                }
                LearnPolicy::None => {
                    skipped_policy += 1;
                    continue;
                }
            };

            // Space alone is weak evidence and never constructs a phrase in one shot.
            if kind == AutoFactKind::Phrase && !ctx.explicit_selection && ctx.parents.is_empty() {
                skipped_policy += 1;
                continue;
            }

            // If any declared parent was already revoked, refuse to form a dependent phrase.
            if ctx
                .parents
                .iter()
                .any(|p| self.tombstones.is_commit_revoked(*p))
            {
                skipped_policy += 1;
                continue;
            }

            let fact_id = FactId::stable(
                writer_scope,
                kind,
                &canonical_key,
                canonical_text,
                ctx.optional_prev.as_deref(),
            );

            let current_watermark = self.tombstones.watermark;
            // New confirmations after a deletion live strictly above the deletion watermark
            // (monotonic epoch bump so newly re-typed words are distinguishable from old deleted ones).
            let fact_epoch = Epoch(current_watermark.0.saturating_add(1));
            let bucket = ctx.timestamp_secs / DEFAULT_BUCKET_SECS;

            let fact = self.auto_facts.entry(fact_id).or_insert_with(|| AutoFact {
                id: fact_id,
                canonical_key: canonical_key.clone(),
                canonical_text: canonical_text.to_owned(),
                kind,
                scope: writer_scope,
                optional_prev: ctx.optional_prev.clone(),
                folded_evidence: 0.0,
                folded_time_secs: ctx.timestamp_secs,
                folded_sessions: BTreeSet::new(),
                recent_evidence: Vec::new(),
                count: 0,
                last_bucket: bucket,
                sessions: BTreeSet::new(),
                explicit_reselect: false,
                source_origin: SourceOrigin::Commit(delta.commit),
                deletion_epoch: fact_epoch,
                promoted: false,
            });

            fact.recent_evidence.push(RecentEvidence {
                commit: delta.commit,
                delta: ctx.evidence_weight,
                time_secs: ctx.timestamp_secs,
                epoch: batch_epoch,
                session_id: ctx.session_id,
            });
            fact.count = fact.count.saturating_add(1);
            fact.last_bucket = fact.last_bucket.max(bucket);
            if fact.sessions.len() < MAX_SESSIONS_PER_FACT {
                fact.sessions.insert(ctx.session_id);
            }
            if ctx.explicit_selection && kind != AutoFactKind::Phrase {
                fact.explicit_reselect = true;
            }
            fact.deletion_epoch = Epoch(fact.deletion_epoch.0.max(fact_epoch.0));
            fact.update_promoted();

            let contrib = ContributionRecord {
                fact_id,
                signed_delta: ctx.evidence_weight,
                time_secs: ctx.timestamp_secs,
                epoch: batch_epoch,
                parents: ctx.parents.clone(),
            };
            let is_new_commit = !self.recent_commits.contains_key(&delta.commit);
            self.recent_commits
                .entry(delta.commit)
                .or_default()
                .push(contrib);
            if is_new_commit {
                self.recent_order.push_back(delta.commit);
            }
            applied_facts += 1;
        }

        folded_commits += self.enforce_recent_commit_cap();
        evicted_auto += self.enforce_auto_lexeme_cap(ctx.timestamp_secs);

        if applied_facts > 0 || folded_commits > 0 || evicted_auto > 0 {
            self.bump_revision_and_rebuild();
        }

        Ok(ApplyOutcome {
            revision: self.revision,
            applied_facts,
            skipped_policy,
            evicted_auto,
            folded_commits,
        })
    }

    /// Insert or update an explicit manual record (pin, binding, demote, phrase).
    /// Fails loudly on invalid keys, internal token IDs, or capacity overflow.
    pub fn upsert_manual(&mut self, mut record: ManualRecord) -> Result<Revision, ProfileError> {
        if self.state_kind == ProfileStateKind::Quarantined {
            return Err(ProfileError::Quarantined);
        }
        validate_canonical_text(&record.canonical_text)?;
        record.canonical_key = match record.language {
            LanguageTag::English => fold_latin_key(&record.canonical_key)?,
            _ => normalize_reading_key(&record.canonical_key)
                .or_else(|_| fold_latin_key(&record.canonical_key))?,
        };
        if record.stable_order == 0 {
            record.stable_order = self.next_manual_order;
            self.next_manual_order = self.next_manual_order.saturating_add(1);
        } else {
            self.next_manual_order = self.next_manual_order.max(record.stable_order + 1);
        }
        record.deletion_epoch = Epoch(
            record
                .deletion_epoch
                .0
                .max(self.tombstones.watermark.0.saturating_add(1)),
        );
        let key = ManualKey::from_record(&record);
        if !self.manual.contains_key(&key) && self.manual.len() >= MAX_MANUAL_RECORDS {
            return Err(ProfileError::ManualCapacityExceeded);
        }
        self.manual.insert(key, record);
        self.bump_revision_and_rebuild();
        Ok(self.revision)
    }

    /// Remove a specific explicit manual record.
    pub fn remove_manual(&mut self, key: &ManualKey) -> Result<bool, ProfileError> {
        if self.state_kind == ProfileStateKind::Quarantined {
            return Err(ProfileError::Quarantined);
        }
        let removed = self.manual.remove(key).is_some();
        if removed {
            self.bump_revision_and_rebuild();
        }
        Ok(removed)
    }

    /// Export ONLY explicit manual records (SPEC-V1 §8: never exports automatic facts).
    pub fn export_manual_only(&self) -> Vec<ManualRecord> {
        let mut records: Vec<ManualRecord> = self.manual.values().cloned().collect();
        records.sort_by_key(|r| (r.scope, r.stable_order, r.canonical_key.clone()));
        records
    }

    /// Exact revocation by `commitId`, transitively cascading to all dependent phrases
    /// whose `parents` reference the revoked commit (or another cascaded commit).
    pub fn revoke_commit(&mut self, root_commit: CommitId) -> RevokeReport {
        // BFS transitive closure over recent commits referencing revoked parents.
        let mut to_revoke = BTreeSet::new();
        let mut queue = VecDeque::new();
        to_revoke.insert(root_commit);
        queue.push_back(root_commit);

        while let Some(target) = queue.pop_front() {
            for (&cid, records) in &self.recent_commits {
                if to_revoke.contains(&cid) {
                    continue;
                }
                if records.iter().any(|r| r.parents.contains(&target)) {
                    to_revoke.insert(cid);
                    queue.push_back(cid);
                }
            }
        }

        let mut affected_facts = BTreeSet::new();
        let mut removed_facts = 0usize;

        for &cid in &to_revoke {
            self.tombstones.revoked_commits.insert(cid);
            if let Some(records) = self.recent_commits.remove(&cid) {
                for rec in records {
                    affected_facts.insert(rec.fact_id);
                    if let Some(fact) = self.auto_facts.get_mut(&rec.fact_id) {
                        let before_len = fact.recent_evidence.len();
                        fact.recent_evidence.retain(|e| e.commit != cid);
                        let removed_entries = before_len.saturating_sub(fact.recent_evidence.len());
                        fact.count = fact.count.saturating_sub(removed_entries as u32);
                        fact.rebuild_sessions();
                        fact.update_promoted();
                        if fact.count == 0
                            && fact.recent_evidence.is_empty()
                            && fact.folded_evidence <= 0.0
                        {
                            self.auto_facts.remove(&rec.fact_id);
                            removed_facts += 1;
                        }
                    }
                }
            }
        }
        self.recent_order.retain(|c| !to_revoke.contains(c));

        self.bump_revision_and_rebuild();
        RevokeReport {
            revision: self.revision,
            revoked_commits: to_revoke.into_iter().collect(),
            affected_facts: affected_facts.len(),
            removed_facts,
        }
    }

    /// Delete all automatic facts matching `(scope, canonical_text)` and advance the
    /// durable deletion watermark.
    pub fn delete_word(
        &mut self,
        scope: ProfileScope,
        canonical_text: &str,
    ) -> Result<DeletionReceipt, ProfileError> {
        let next_watermark = Epoch(self.tombstones.watermark.0.saturating_add(1));
        self.tombstones.watermark = next_watermark;
        self.tombstones
            .deleted_words
            .insert((scope, canonical_text.to_owned()), next_watermark);
        self.fence_ack_gate(self.grant, next_watermark)?;

        let mut purged_fact_ids = BTreeSet::new();
        self.auto_facts.retain(|id, fact| {
            let hit = fact.scope == scope && fact.canonical_text == canonical_text;
            if hit {
                purged_fact_ids.insert(*id);
            }
            !hit
        });
        let purged_commits = self.purge_commits_for_facts(&purged_fact_ids);
        self.bump_revision_and_rebuild();
        Ok(DeletionReceipt {
            revision: self.revision,
            deletion_watermark: next_watermark,
            purged_facts: purged_fact_ids.len(),
            purged_commits,
        })
    }

    /// Delete all automatic facts in `scope` and advance the durable deletion watermark.
    pub fn delete_scope(&mut self, scope: ProfileScope) -> Result<DeletionReceipt, ProfileError> {
        let next_watermark = Epoch(self.tombstones.watermark.0.saturating_add(1));
        self.tombstones.watermark = next_watermark;
        self.tombstones.deleted_scopes.insert(scope, next_watermark);
        self.fence_ack_gate(self.grant, next_watermark)?;

        let mut purged_fact_ids = BTreeSet::new();
        self.auto_facts.retain(|id, fact| {
            let hit = fact.scope == scope;
            if hit {
                purged_fact_ids.insert(*id);
            }
            !hit
        });
        let purged_commits = self.purge_commits_for_facts(&purged_fact_ids);
        self.bump_revision_and_rebuild();
        Ok(DeletionReceipt {
            revision: self.revision,
            deletion_watermark: next_watermark,
            purged_facts: purged_fact_ids.len(),
            purged_commits,
        })
    }

    /// Delete all automatic facts across all scopes and advance the durable clear watermark.
    pub fn delete_all_auto(&mut self) -> Result<DeletionReceipt, ProfileError> {
        let next_watermark = Epoch(self.tombstones.watermark.0.saturating_add(1));
        self.tombstones.watermark = next_watermark;
        self.tombstones.clear_watermark = next_watermark;
        self.fence_ack_gate(self.grant, next_watermark)?;

        let purged_facts = self.auto_facts.len();
        let purged_commits = self.recent_commits.len();
        self.auto_facts.clear();
        self.recent_commits.clear();
        self.recent_order.clear();
        self.bump_revision_and_rebuild();
        Ok(DeletionReceipt {
            revision: self.revision,
            deletion_watermark: next_watermark,
            purged_facts,
            purged_commits,
        })
    }

    /// Advance the permission revocation barrier (`permission_epoch`).
    /// Does NOT delete stored data ("关闭访问不删除"), immediately rejects stale in-flight
    /// batches and invalidates older views.
    pub fn revoke_permission(
        &mut self,
        new_grant: Grant,
    ) -> Result<RevocationReceipt, ProfileError> {
        if new_grant.epoch <= self.permission_epoch {
            return Err(ProfileError::StalePermissionEpoch);
        }
        self.fence_ack_gate(new_grant, self.tombstones.watermark)?;
        self.grant = new_grant;
        self.permission_epoch = new_grant.epoch;
        self.revision = Revision(self.revision.0.saturating_add(1));
        Ok(RevocationReceipt {
            revision: self.revision,
            permission_epoch: self.permission_epoch,
        })
    }

    /// Import an already-migrated automatic fact (e.g. from Stage 4 migration bridge),
    /// strictly enforcing tombstones, deletion watermark, sensitive filtering, and caps.
    pub fn import_migrated_auto(
        &mut self,
        mut fact: AutoFact,
        now_secs: u64,
    ) -> Result<bool, ProfileError> {
        if self.state_kind == ProfileStateKind::Quarantined {
            return Err(ProfileError::Quarantined);
        }
        validate_canonical_text(&fact.canonical_text)?;
        if is_sensitive(&fact.canonical_text) || is_sensitive(&fact.canonical_key) {
            return Err(ProfileError::SensitiveContent);
        }
        fact.canonical_key = match fact.kind {
            AutoFactKind::English => fold_latin_key(&fact.canonical_key)?,
            _ => normalize_reading_key(&fact.canonical_key)?,
        };
        if self.tombstones.is_fact_tombstoned(&fact) {
            return Ok(false);
        }
        fact.id = FactId::stable(
            fact.scope,
            fact.kind,
            &fact.canonical_key,
            &fact.canonical_text,
            fact.optional_prev.as_deref(),
        );
        fact.update_promoted();
        self.auto_facts.insert(fact.id, fact);
        self.enforce_auto_lexeme_cap(now_secs);
        self.bump_revision_and_rebuild();
        Ok(true)
    }

    /// Batch-import already-migrated automatic facts, enforcing caps and rebuilding
    /// the immutable index snapshot ONCE at the end (O(N log N) instead of O(N^2)).
    pub fn import_migrated_auto_batch(
        &mut self,
        facts: impl IntoIterator<Item = AutoFact>,
        now_secs: u64,
    ) -> Result<(usize, usize), ProfileError> {
        if self.state_kind == ProfileStateKind::Quarantined {
            return Err(ProfileError::Quarantined);
        }
        let mut imported = 0usize;
        let mut skipped_tombstoned = 0usize;
        for mut fact in facts {
            validate_canonical_text(&fact.canonical_text)?;
            if is_sensitive(&fact.canonical_text) || is_sensitive(&fact.canonical_key) {
                return Err(ProfileError::SensitiveContent);
            }
            fact.canonical_key = match fact.kind {
                AutoFactKind::English => fold_latin_key(&fact.canonical_key)?,
                _ => normalize_reading_key(&fact.canonical_key)?,
            };
            if self.tombstones.is_fact_tombstoned(&fact) {
                skipped_tombstoned += 1;
                continue;
            }
            fact.id = FactId::stable(
                fact.scope,
                fact.kind,
                &fact.canonical_key,
                &fact.canonical_text,
                fact.optional_prev.as_deref(),
            );
            fact.update_promoted();
            self.auto_facts.insert(fact.id, fact);
            imported += 1;
        }
        if imported > 0 {
            self.enforce_auto_lexeme_cap(now_secs);
            self.bump_revision_and_rebuild();
        }
        Ok((imported, skipped_tombstoned))
    }

    /// Capture a portable durable backup of the current profile state.
    pub fn export_backup(&self) -> DurableProfileBackup {
        DurableProfileBackup {
            profile_id: self.profile_id,
            revision: self.revision,
            permission_epoch: self.permission_epoch,
            deletion_watermark: self.tombstones.watermark,
            manual_records: self.export_manual_only(),
            auto_facts: self.auto_facts.values().cloned().collect(),
            recent_commits: self.recent_commits.clone(),
            recent_order: self.recent_order.iter().copied().collect(),
            tombstones: self.tombstones.clone(),
        }
    }

    /// Restore from a backup snapshot while strictly enforcing the monotonic durable
    /// `deletion_watermark` and durable external tombstones (tombstone-first crash recovery).
    ///
    /// * If `external_tombstones` is `None` and `backup.deletion_watermark < durable_watermark`,
    ///   rejects the stale backup outright with [`ProfileError::StaleDeletionWatermark`].
    /// * When `external_tombstones` is supplied (e.g. A/B slot fallback with durable
    ///   tombstone log), applies the merged tombstones FIRST so zero deleted/revoked items
    ///   can ever resurrect, and keeps `watermark = max(backup, durable)`.
    pub fn restore_from_backup(
        &mut self,
        backup: &DurableProfileBackup,
        durable_watermark: Epoch,
        external_tombstones: Option<&DeletionTombstones>,
        now_secs: u64,
    ) -> Result<usize, ProfileError> {
        let mut merged_tombstones = self.tombstones.clone();
        merged_tombstones.merge(&backup.tombstones);
        if let Some(ext) = external_tombstones {
            merged_tombstones.merge(ext);
        }
        let required_watermark = Epoch(durable_watermark.0.max(self.tombstones.watermark.0));
        if external_tombstones.is_none() && backup.deletion_watermark < required_watermark {
            return Err(ProfileError::StaleDeletionWatermark);
        }
        if merged_tombstones.watermark < required_watermark {
            return Err(ProfileError::StaleDeletionWatermark);
        }

        // Tombstones first: never allow deleted words, scopes, cleared epochs, or revoked commits
        // to resurrect from an older backup slot.
        self.revision = self.revision.max(backup.revision);
        self.tombstones = merged_tombstones;
        self.tombstones.watermark = Epoch(self.tombstones.watermark.0.max(required_watermark.0));
        self.permission_epoch = Epoch(self.permission_epoch.0.max(backup.permission_epoch.0));

        self.manual.clear();
        for record in &backup.manual_records {
            let key = ManualKey::from_record(record);
            self.next_manual_order = self.next_manual_order.max(record.stable_order + 1);
            self.manual.insert(key, record.clone());
        }

        self.auto_facts.clear();
        self.recent_commits.clear();
        self.recent_order.clear();

        let mut restored_facts = 0usize;
        for fact in &backup.auto_facts {
            if self.tombstones.is_fact_tombstoned(fact) {
                continue;
            }
            let mut scrubbed = fact.clone();
            scrubbed
                .recent_evidence
                .retain(|e| !self.tombstones.is_commit_revoked(e.commit));
            scrubbed.rebuild_sessions();
            if scrubbed.recent_evidence.is_empty() && scrubbed.folded_evidence <= 0.0 {
                continue;
            }
            scrubbed.update_promoted();
            self.auto_facts.insert(scrubbed.id, scrubbed);
            restored_facts += 1;
        }

        for &cid in &backup.recent_order {
            if self.tombstones.is_commit_revoked(cid) {
                continue;
            }
            if let Some(entries) = backup.recent_commits.get(&cid) {
                let kept: Vec<_> = entries
                    .iter()
                    .filter(|e| {
                        self.auto_facts.contains_key(&e.fact_id)
                            && !e
                                .parents
                                .iter()
                                .any(|p| self.tombstones.is_commit_revoked(*p))
                    })
                    .cloned()
                    .collect();
                if !kept.is_empty() {
                    self.recent_commits.insert(cid, kept);
                    self.recent_order.push_back(cid);
                }
            }
        }

        self.enforce_recent_commit_cap();
        self.enforce_auto_lexeme_cap(now_secs);
        self.bump_revision_and_rebuild();
        Ok(restored_facts)
    }

    // ---- Internal helpers ----

    pub fn bound_scope(&self) -> ProfileScope {
        self.bound_scope
    }

    fn fence_ack_gate(&mut self, grant: Grant, deletion: Epoch) -> Result<(), ProfileError> {
        self.ack_gate
            .fence(grant, deletion)
            .map_err(|_| ProfileError::StalePermissionEpoch)
    }

    /// Fold oldest non-depended commits once `recent_commits.len() > MAX_RECENT_COMMITS`.
    /// SPEC-V1 §8: "依赖未过窗不得提前折叠" — a parent commit is NEVER folded while any
    /// dependent phrase commit remains inside `recent_commits`.
    fn enforce_recent_commit_cap(&mut self) -> usize {
        let mut folded = 0usize;
        while self.recent_order.len() > MAX_RECENT_COMMITS {
            // Collect all parent commits currently referenced by any commit in the window.
            let mut protected_parents = BTreeSet::new();
            for records in self.recent_commits.values() {
                for rec in records {
                    for &parent in &rec.parents {
                        protected_parents.insert(parent);
                    }
                }
            }
            // Pick the oldest commit that is NOT a protected parent of an in-window dependent.
            let victim_pos = self
                .recent_order
                .iter()
                .position(|cid| !protected_parents.contains(cid));
            let Some(pos) = victim_pos else {
                break;
            };
            let Some(victim) = self.recent_order.remove(pos) else {
                break;
            };
            if let Some(records) = self.recent_commits.remove(&victim) {
                for rec in records {
                    if let Some(fact) = self.auto_facts.get_mut(&rec.fact_id) {
                        for e in &fact.recent_evidence {
                            if e.commit == victim
                                && fact.folded_sessions.len() < MAX_SESSIONS_PER_FACT
                            {
                                fact.folded_sessions.insert(e.session_id);
                            }
                        }
                        fact.recent_evidence.retain(|e| e.commit != victim);
                        if rec.signed_delta.is_finite() && rec.signed_delta > 0.0 {
                            if fact.folded_evidence <= 0.0 {
                                fact.folded_evidence = rec.signed_delta;
                                fact.folded_time_secs = rec.time_secs;
                            } else {
                                // Time-anchored exponential fold to the newer anchor.
                                let anchor = fact.folded_time_secs.max(rec.time_secs);
                                let h = self.scoring.half_life_secs.max(1.0);
                                let d1 = fact.folded_evidence
                                    * 2.0_f64.powf(
                                        -(anchor.saturating_sub(fact.folded_time_secs) as f64) / h,
                                    );
                                let d2 = rec.signed_delta
                                    * 2.0_f64
                                        .powf(-(anchor.saturating_sub(rec.time_secs) as f64) / h);
                                fact.folded_evidence = d1 + d2;
                                fact.folded_time_secs = anchor;
                            }
                        }
                    }
                }
                folded += 1;
            }
        }
        folded
    }

    /// Evict lowest-utility automatic facts once `auto_facts.len() > MAX_AUTO_LEXEMES`.
    /// Manual records are completely isolated and NEVER evicted.
    fn enforce_auto_lexeme_cap(&mut self, now_secs: u64) -> usize {
        if self.auto_facts.len() <= MAX_AUTO_LEXEMES {
            return 0;
        }
        let excess = self.auto_facts.len() - MAX_AUTO_LEXEMES;
        let mut ranked: Vec<(FactId, f64)> = self
            .auto_facts
            .iter()
            .map(|(&id, fact)| (id, fact.utility(now_secs, self.scoring)))
            .collect();
        ranked.sort_by(|a, b| a.1.total_cmp(&b.1).then_with(|| a.0.cmp(&b.0)));

        let mut evicted_ids = BTreeSet::new();
        for (id, _) in ranked.into_iter().take(excess) {
            self.auto_facts.remove(&id);
            evicted_ids.insert(id);
        }
        self.purge_commits_for_facts(&evicted_ids);
        evicted_ids.len()
    }

    fn purge_commits_for_facts(&mut self, fact_ids: &BTreeSet<FactId>) -> usize {
        if fact_ids.is_empty() {
            return 0;
        }
        let mut removed_commits = 0usize;
        self.recent_commits.retain(|_, entries| {
            entries.retain(|e| !fact_ids.contains(&e.fact_id));
            if entries.is_empty() {
                removed_commits += 1;
                false
            } else {
                true
            }
        });
        self.recent_order
            .retain(|c| self.recent_commits.contains_key(c));
        removed_commits
    }

    fn bump_revision_and_rebuild(&mut self) {
        self.revision = Revision(self.revision.0.saturating_add(1));
        let mut manual_by_key: BTreeMap<(ProfileScope, String), Vec<ManualRecord>> =
            BTreeMap::new();
        for record in self.manual.values() {
            manual_by_key
                .entry((record.scope, record.canonical_key.clone()))
                .or_default()
                .push(record.clone());
        }
        let mut auto_by_reading: BTreeMap<(ProfileScope, String), Vec<AutoFact>> = BTreeMap::new();
        let mut auto_by_latin: BTreeMap<(ProfileScope, String), Vec<AutoFact>> = BTreeMap::new();
        for fact in self.auto_facts.values() {
            if !fact.is_active() {
                continue;
            }
            if fact.kind == AutoFactKind::English {
                auto_by_latin
                    .entry((fact.scope, fact.canonical_key.clone()))
                    .or_default()
                    .push(fact.clone());
            } else {
                auto_by_reading
                    .entry((fact.scope, fact.canonical_key.clone()))
                    .or_default()
                    .push(fact.clone());
            }
        }
        let mut compact: BTreeMap<_, BTreeSet<String>> = BTreeMap::new();
        for (scope, key) in manual_by_key
            .keys()
            .chain(auto_by_reading.keys())
            .chain(auto_by_latin.keys())
        {
            compact
                .entry((*scope, key.replace('\'', "")))
                .or_default()
                .insert(key.clone());
        }
        self.cached_data = Arc::new(SnapshotData {
            compact,
            scoring: self.scoring,
            manual_by_key,
            auto_by_reading,
            auto_by_latin,
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{
        Action, AlignId, BucketId, Dispatcher, Effect, Estimate, Event, Evidence, Flags,
        HostResult, Intent, KeySeqId, Origin, Quality, RawPos, RawRange, Reason, RequestId, Route,
        Session, SourceId, Threshold, Tier, project, verify,
    };

    fn base_grant(epoch: u64) -> Grant {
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

    fn base_stamp(raw: &str, scope: ProfileScope, epoch: u64, deletion: u64) -> InputStamp {
        InputStamp {
            raw: raw.into(),
            cursor: raw.len(),
            grant: base_grant(epoch),
            scope: scope.to_v1_scope(),
            deletion: Epoch(deletion),
            profile: ProfileId(42),
            ..Default::default()
        }
    }

    fn make_verified_batch(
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
        let write = |text: &str, cut, policy| Action {
            effect: Effect::Write {
                cut: RawPos::new(raw, cut).unwrap(),
                out: text.into(),
            },
            display: text.into(),
            canonical: Some(text.into()),
            evidence: vec![Evidence {
                raw: RawRange::new(raw, 0, cut).unwrap(),
                align: AlignId(0),
                typed: KeySeqId(0),
                reading: None,
                scope: s.scope,
                source: if policy == LearnPolicy::EnglishExplicit {
                    SourceId(3)
                } else {
                    SourceId(0)
                },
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
        let act = write(text, raw.len(), policy);
        let act = if policy == LearnPolicy::Chinese {
            let rows: &[(&str, u8)] = match text {
                "你" => &[("ni", 2)],
                "项目" => &[("xiang", 5), ("mu", 7)],
                "西" => &[("xi", 2)],
                "安" => &[("an", 2)],
                "西安" => &[("xi", 2), ("an", 4)],
                "甲" => &[("a", 1)],
                "乙" => &[("b", 1)],
                "甲乙" => &[("a", 1), ("b", 2)],
                "密" => &[("mi", 2)],
                "好" => &[("hao", 3)],
                _ => panic!("missing test reading"),
            };
            crate::v1::tests::with_reading(act, raw, rows)
        } else {
            act
        };
        // A calibrated long write needs a separate space-eligible fallback.
        // Explicitly select the full write, wherever projection placed it.
        let fallback = (visible(text) > 2).then(|| {
            let cut = raw.chars().next().unwrap().len_utf8();
            write(&raw[..cut], cut, LearnPolicy::None)
        });
        let page = project(s, [act].into_iter().chain(fallback), &limits);
        session.install(page).unwrap();
        let index = session
            .visible_actions()
            .iter()
            .position(|a| a.display.as_ref() == text && a.rest(raw) == Some(""))
            .expect("expected full write in the projected window");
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
        let grant = session.stamp().grant;
        verify(session, HostResult::Applied(expected), grant).unwrap()
    }

    #[test]
    fn permission_gated_projection_returns_empty_with_zero_storage_probes() {
        let stamp = base_stamp("nihao", ProfileScope::Global, 1, 0);
        let mut writer = ProfileWriter::new(&stamp);
        writer
            .upsert_manual(ManualRecord {
                canonical_key: "ni'hao".into(),
                canonical_text: "你好".into(),
                language: LanguageTag::Chinese,
                layout: None,
                scope: ProfileScope::Global,
                kind: ManualKind::Pin { order: 0 },
                stable_order: 1,
                deletion_epoch: Epoch(1),
            })
            .unwrap();

        let probes_before = writer.storage_probes();
        for (privacy, grant) in [
            (PrivacyState::Unknown, base_grant(1)),
            (PrivacyState::Private, base_grant(1)),
            (
                PrivacyState::Normal,
                Grant {
                    personal: false,
                    ..base_grant(1)
                },
            ),
            (PrivacyState::Normal, base_grant(0)), // stale permission epoch
        ] {
            let snap = writer.project(ProfileScope::Global, grant, privacy);
            assert!(snap.is_empty());
            assert!(!snap.is_authorized());
            assert!(snap.contract_view().index.is_none());
            assert!(snap.lookup_exact_reading("ni'hao", 1000).is_empty());
            assert!(snap.lookup_manual("ni'hao").is_empty());
            assert_eq!(snap.score_candidate("ni'hao", "你好", 1000).auto_score, 0.0);
        }
        assert_eq!(
            writer.storage_probes(),
            probes_before,
            "Unknown/Private/unauthorized projections MUST perform zero internal storage lookups"
        );

        // Authorized Normal projection succeeds and exposes the pin.
        let snap = writer.project(ProfileScope::Global, base_grant(1), PrivacyState::Normal);
        assert!(snap.is_authorized());
        assert!(snap.contract_view().index.is_some());
        assert_eq!(writer.storage_probes(), probes_before + 1);
        let hits = snap.lookup_exact_reading("ni'hao", 1000);
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].canonical_text, "你好");
        assert_eq!(hits[0].score.pin_order, Some(0));

        // Disabled and Quarantined states also fail closed with 0 probes.
        let probes_now = writer.storage_probes();
        for st in [ProfileStateKind::Disabled, ProfileStateKind::Quarantined] {
            writer.set_state_kind(st);
            let s = writer.project(ProfileScope::Global, base_grant(1), PrivacyState::Normal);
            assert!(s.is_empty());
            assert!(s.contract_view().index.is_none());
        }
        assert_eq!(writer.storage_probes(), probes_now);
    }

    #[test]
    fn scoring_formula_decay_cap_demotion_and_single_source_dedup() {
        let params = ScoringParams {
            cap_g: 2.5,
            weight_w: 1.5,
            half_life_secs: 100.0,
            max_demote_penalty: 3.0,
        };
        // Exact formula: min(G, w * log1p(sum(ev * 2^(-age/H))))
        let s0 = compute_auto_score(&[(1.0, 1000)], 1000, params);
        let expected0 = (1.5 * (1.0_f64).ln_1p()).min(2.5);
        assert!((s0 - expected0).abs() < 1e-12);

        // One half-life later: evidence halves.
        let s1 = compute_auto_score(&[(1.0, 1000)], 1100, params);
        let expected1 = (1.5 * (0.5_f64).ln_1p()).min(2.5);
        assert!((s1 - expected1).abs() < 1e-12);

        // Large evidence saturates cleanly at cap G.
        let s_cap = compute_auto_score(&[(10_000.0, 1000)], 1000, params);
        assert_eq!(s_cap, 2.5);

        // Bounded negative manual demotion.
        assert_eq!(compute_demotion_penalty(2, params), -1.0);
        assert_eq!(compute_demotion_penalty(999, params), -3.0);

        // Single-source deduplication between Domain(7) and Global:
        let dom = ProfileScope::Domain(ScopeId(7));
        let stamp_g = base_stamp("ni", ProfileScope::Global, 0, 0);
        let mut writer = ProfileWriter::with_params(&stamp_g, params, ProfileStateKind::Ready);
        let mut session = Session::new(stamp_g.clone()).unwrap();
        let mut disp = Dispatcher::default();

        // Confirm in Global.
        let b1 = make_verified_batch(&mut session, &mut disp, "ni", "你", LearnPolicy::Chinese);
        writer
            .apply_confirmed(b1, ConfirmContext::explicit_word("ni", 1, 1000))
            .unwrap();

        // Confirm same word in Domain(7).
        let stamp_d = base_stamp("ni", dom, 0, 0);
        writer.rebind_session_gate(&stamp_d).unwrap();
        let mut session_d = Session::new(stamp_d).unwrap();
        let b2 = make_verified_batch(&mut session_d, &mut disp, "ni", "你", LearnPolicy::Chinese);
        writer
            .apply_confirmed(b2, ConfirmContext::explicit_word("ni", 2, 1000))
            .unwrap();

        // Domain(7) projection MUST NOT double-count Domain + Global.
        let snap_d = writer.project(dom, base_grant(0), PrivacyState::Normal);
        let score = snap_d.score_candidate("ni", "你", 1000);
        assert!(
            (score.auto_score - expected0).abs() < 1e-12,
            "near-domain and global must never double-count: got {}, expected {}",
            score.auto_score,
            expected0
        );

        // Manual demotion adds bounded negative penalty without removing fact.
        writer
            .upsert_manual(ManualRecord {
                canonical_key: "ni".into(),
                canonical_text: "你".into(),
                language: LanguageTag::Chinese,
                layout: None,
                scope: dom,
                kind: ManualKind::Demote { strength: 10 },
                stable_order: 0,
                deletion_epoch: Epoch(1),
            })
            .unwrap();
        let snap_d2 = writer.project(dom, base_grant(0), PrivacyState::Normal);
        let demoted = snap_d2.score_candidate("ni", "你", 1000);
        assert_eq!(demoted.demotion_penalty, -3.0);
        assert!((demoted.net_score - (expected0 - 3.0)).abs() < 1e-12);
    }

    #[test]
    fn cross_app_scope_isolation_and_latin_prefix_lookup() {
        let dom_a = ProfileScope::Domain(ScopeId(101));
        let dom_b = ProfileScope::Domain(ScopeId(202));
        let stamp_a = base_stamp("git", dom_a, 0, 0);
        let mut writer = ProfileWriter::new(&stamp_a);
        let mut session_a = Session::new(stamp_a).unwrap();
        let mut disp = Dispatcher::default();

        let b_en = make_verified_batch(
            &mut session_a,
            &mut disp,
            "git",
            "GitHub",
            LearnPolicy::EnglishExplicit,
        );
        // The selected word supplies the key even when raw and hint are only a prefix.
        let mut ctx = ConfirmContext::explicit_word("git", 1, 5000);
        ctx.kind = AutoFactKind::English;
        ctx.is_enter_english = true;
        writer.apply_confirmed(b_en, ctx).unwrap();

        let b_zh = make_verified_batch(
            &mut session_a,
            &mut disp,
            "xiangmu",
            "项目",
            LearnPolicy::Chinese,
        );
        writer
            .apply_confirmed(b_zh, ConfirmContext::explicit_word("xiang'mu", 1, 5000))
            .unwrap();

        // Domain A sees folded Latin "github" -> "GitHub" and prefix "xiang" -> "项目".
        let snap_a = writer.project(dom_a, base_grant(0), PrivacyState::Normal);
        let latin_hits = snap_a.lookup_folded_latin("git", 5000, 10);
        assert_eq!(latin_hits.len(), 1);
        assert_eq!(latin_hits[0].canonical_key, "github");
        assert_eq!(latin_hits[0].canonical_text, "GitHub");
        let pref_hits = snap_a.lookup_prefix_reading("xiang", 5000, 10);
        assert_eq!(pref_hits.len(), 1);
        assert_eq!(pref_hits[0].canonical_text, "项目");

        // Domain B and Global see ZERO items from Domain A (no cross-domain leakage/auto-promotion).
        for other in [dom_b, ProfileScope::Global] {
            let snap = writer.project(other, base_grant(0), PrivacyState::Normal);
            assert!(snap.lookup_folded_latin("git", 5000, 10).is_empty());
            assert!(snap.lookup_prefix_reading("xiang", 5000, 10).is_empty());
        }
    }

    #[test]
    fn exact_commit_revocation_cascades_to_dependent_phrases_and_protects_parents() {
        let stamp = base_stamp("ni", ProfileScope::Global, 0, 0);
        let mut writer = ProfileWriter::new(&stamp);
        let mut session = Session::new(stamp).unwrap();
        let mut disp = Dispatcher::default();

        // Two parent commits P1 ("西") and P2 ("安").
        let b_p1 = make_verified_batch(&mut session, &mut disp, "xi", "西", LearnPolicy::Chinese);
        let p1_id = b_p1.receipt().parts[0].commit_id;
        writer
            .apply_confirmed(b_p1, ConfirmContext::explicit_word("xi", 1, 1000))
            .unwrap();

        let b_p2 = make_verified_batch(&mut session, &mut disp, "an", "安", LearnPolicy::Chinese);
        let p2_id = b_p2.receipt().parts[0].commit_id;
        writer
            .apply_confirmed(b_p2, ConfirmContext::explicit_word("an", 1, 1001))
            .unwrap();

        // Dependent constructed phrase "西安" confirmed 3 times across 2 sessions,
        // with first confirmation linked to parents [p1_id, p2_id].
        for (sess, ts, parents) in [
            (1, 1002, vec![p1_id, p2_id]),
            (2, 2000, vec![]),
            (2, 2001, vec![]),
        ] {
            let bp = make_verified_batch(
                &mut session,
                &mut disp,
                "xian",
                "西安",
                LearnPolicy::Chinese,
            );
            writer
                .apply_confirmed(
                    bp,
                    ConfirmContext::constructed_phrase("xi'an", sess, ts, parents),
                )
                .unwrap();
        }

        let snap_before = writer.project(ProfileScope::Global, base_grant(0), PrivacyState::Normal);
        assert_eq!(snap_before.lookup_exact_reading("xi", 2001).len(), 1);
        assert_eq!(snap_before.lookup_exact_reading("xi'an", 2001).len(), 1);

        // Revoking P1 cascades to the dependent phrase commit, dropping its confirmations from 3 -> 2
        // (and sessions from 2 -> 1), immediately demoting "西安" and removing "西".
        let report = writer.revoke_commit(p1_id);
        assert!(report.revoked_commits.len() >= 2);
        assert!(report.revoked_commits.contains(&p1_id));

        let snap_after = writer.project(ProfileScope::Global, base_grant(0), PrivacyState::Normal);
        assert!(snap_after.lookup_exact_reading("xi", 2001).is_empty());
        assert!(
            snap_after.lookup_exact_reading("xi'an", 2001).is_empty(),
            "cascaded revocation must demote/remove dependent phrase"
        );
        // Unrelated parent P2 ("安") remains intact.
        assert_eq!(snap_after.lookup_exact_reading("an", 2001).len(), 1);
    }

    #[test]
    fn recent_commit_window_cap_2048_never_folds_protected_parent_ahead_of_child() {
        let stamp = base_stamp("a", ProfileScope::Global, 0, 0);
        let mut writer = ProfileWriter::new(&stamp);
        let mut session = Session::new(stamp).unwrap();
        let mut disp = Dispatcher::default();

        // Insert parent P at index 0.
        let b_parent =
            make_verified_batch(&mut session, &mut disp, "a", "甲", LearnPolicy::Chinese);
        let parent_id = b_parent.receipt().parts[0].commit_id;
        writer
            .apply_confirmed(b_parent, ConfirmContext::explicit_word("a", 1, 1000))
            .unwrap();

        // Insert 2,047 unrelated commits so window is at capacity 2,048.
        for i in 0..2_047u64 {
            let b = make_verified_batch(&mut session, &mut disp, "b", "乙", LearnPolicy::Chinese);
            writer
                .apply_confirmed(b, ConfirmContext::explicit_word("b", 1, 1001 + i))
                .unwrap();
        }
        assert_eq!(writer.recent_commit_count(), MAX_RECENT_COMMITS);

        // Now insert a dependent phrase referencing `parent_id` as the 2,049th commit!
        // Because `parent_id` is still referenced by the dependent commit, the oldest UNREFERENCED
        // commit (first "乙") must be folded instead of `parent_id`.
        let b_child =
            make_verified_batch(&mut session, &mut disp, "ab", "甲乙", LearnPolicy::Chinese);
        let child_id = b_child.receipt().parts[0].commit_id;
        writer
            .apply_confirmed(
                b_child,
                ConfirmContext::constructed_phrase("a'b", 1, 5000, vec![parent_id]),
            )
            .unwrap();

        assert_eq!(writer.recent_commit_count(), MAX_RECENT_COMMITS);
        assert!(
            writer.recent_commits.contains_key(&parent_id),
            "parent commit MUST NOT be folded while dependent phrase remains in window"
        );
        assert!(writer.recent_commits.contains_key(&child_id));
    }

    #[test]
    fn auto_lexeme_cap_10000_evicts_lowest_utility_and_preserves_manual() {
        let stamp = base_stamp("a", ProfileScope::Global, 0, 0);
        let mut writer = ProfileWriter::new(&stamp);
        writer
            .upsert_manual(ManualRecord {
                canonical_key: "pin".into(),
                canonical_text: "手工置顶".into(),
                language: LanguageTag::Chinese,
                layout: None,
                scope: ProfileScope::Global,
                kind: ManualKind::Pin { order: 0 },
                stable_order: 1,
                deletion_epoch: Epoch(1),
            })
            .unwrap();

        // Populate 10,005 auto facts via batch migrated import (bounded by MAX_AUTO_LEXEMES).
        let batch: Vec<AutoFact> = (0..10_005u32)
            .map(|i| AutoFact {
                id: FactId(0),
                canonical_key: format!("k{i}"),
                canonical_text: format!("词{i}"),
                kind: AutoFactKind::Word,
                scope: ProfileScope::Global,
                optional_prev: None,
                folded_evidence: if i == 0 {
                    0.01
                } else {
                    1.0 + f64::from(i % 10)
                },
                folded_time_secs: if i == 0 { 1 } else { 100_000 },
                folded_sessions: [1, 2].into_iter().collect(),
                recent_evidence: Vec::new(),
                count: 2,
                last_bucket: 1,
                sessions: [1, 2].into_iter().collect(),
                explicit_reselect: true,
                source_origin: SourceOrigin::StableHash(u64::from(i) + 1),
                deletion_epoch: Epoch(1),
                promoted: true,
            })
            .collect();
        writer.import_migrated_auto_batch(batch, 100_000).unwrap();
        assert_eq!(writer.auto_fact_count(), MAX_AUTO_LEXEMES);
        assert_eq!(writer.manual_record_count(), 1);
        let snap = writer.project(ProfileScope::Global, base_grant(0), PrivacyState::Normal);
        assert!(
            snap.lookup_exact_reading("k0", 100_000).is_empty(),
            "lowest-utility auto fact k0 should have been evicted"
        );
        assert_eq!(snap.lookup_manual("pin").len(), 1);
        // Manual export NEVER leaks automatic facts.
        assert_eq!(writer.export_manual_only().len(), 1);
    }

    #[test]
    fn deletion_watermark_prevents_backup_resurrection_and_permission_epoch_fences_stale() {
        let stamp = base_stamp("mi", ProfileScope::Global, 1, 0);
        let mut writer = ProfileWriter::new(&stamp);
        let mut session = Session::new(stamp.clone()).unwrap();
        let mut disp = Dispatcher::default();

        let b1 = make_verified_batch(&mut session, &mut disp, "mi", "密", LearnPolicy::Chinese);
        writer
            .apply_confirmed(b1, ConfirmContext::explicit_word("mi", 1, 1000))
            .unwrap();
        let backup_before_delete = writer.export_backup();

        // Delete word "密" -> bumps deletion watermark to 1.
        let del = writer.delete_word(ProfileScope::Global, "密").unwrap();
        assert_eq!(del.deletion_watermark, Epoch(1));
        assert_eq!(del.purged_facts, 1);
        let durable_tombstones = writer.tombstones().clone();

        // Attempting to restore older backup WITHOUT tombstones is rejected.
        let mut fresh = ProfileWriter::new(&base_stamp("mi", ProfileScope::Global, 1, 1));
        assert_eq!(
            fresh.restore_from_backup(&backup_before_delete, Epoch(1), None, 2000),
            Err(ProfileError::StaleDeletionWatermark)
        );

        // Restoring older backup WITH durable tombstones (A/B slot fallback) scrubs "密": 0 resurrections.
        let restored = fresh
            .restore_from_backup(
                &backup_before_delete,
                Epoch(1),
                Some(&durable_tombstones),
                2000,
            )
            .unwrap();
        assert_eq!(restored, 0);
        let snap = fresh.project(ProfileScope::Global, base_grant(1), PrivacyState::Normal);
        assert!(snap.lookup_exact_reading("mi", 2000).is_empty());

        // Permission epoch revocation barrier: revoke access without deleting records.
        let mut revoked_grant = base_grant(2);
        revoked_grant.personal = false;
        revoked_grant.learn = false;
        let old_snap = writer.project(ProfileScope::Global, base_grant(1), PrivacyState::Normal);
        let rev = writer.revoke_permission(revoked_grant).unwrap();
        assert_eq!(rev.permission_epoch, Epoch(2));
        assert!(!old_snap.is_valid_for(writer.permission_epoch(), writer.deletion_watermark()));

        // In-flight batch from old epoch 1 is rejected.
        let stale_batch =
            make_verified_batch(&mut session, &mut disp, "hao", "好", LearnPolicy::Chinese);
        assert_eq!(
            writer.apply_confirmed(stale_batch, ConfirmContext::explicit_word("hao", 1, 2000)),
            Err(ProfileError::StalePermissionEpoch)
        );
    }

    #[test]
    fn internal_token_ids_and_sensitive_text_are_rejected() {
        assert_eq!(
            normalize_reading_key("tok#12345"),
            Err(ProfileError::InternalTokenIdForbidden)
        );
        assert_eq!(
            validate_canonical_text("pkg_tok:99"),
            Err(ProfileError::InternalTokenIdForbidden)
        );

        // Only the selected text should trigger the sensitive-content check.
        let raw = "pwd";
        assert!(!is_sensitive(raw));
        let stamp = base_stamp(raw, ProfileScope::Global, 0, 0);
        let mut writer = ProfileWriter::new(&stamp);
        let mut session = Session::new(stamp).unwrap();
        let mut disp = Dispatcher::default();
        let b = make_verified_batch(
            &mut session,
            &mut disp,
            raw,
            "password123",
            LearnPolicy::EnglishExplicit,
        );
        let mut ctx = ConfirmContext::explicit_word(raw, 1, 1000);
        ctx.kind = AutoFactKind::English;
        assert_eq!(
            writer.apply_confirmed(b, ctx),
            Err(ProfileError::SensitiveContent)
        );
        assert_eq!(writer.auto_fact_count(), 0);
        assert_eq!(writer.recent_commit_count(), 0);
    }
}

mod scope_codec {
    use super::ScopeId;
    use serde::{Deserialize, Deserializer, Serializer};
    pub fn serialize<S: Serializer>(id: &ScopeId, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_u64(id.0)
    }
    pub fn deserialize<'de, D: Deserializer<'de>>(d: D) -> Result<ScopeId, D::Error> {
        u64::deserialize(d).map(ScopeId)
    }
}
