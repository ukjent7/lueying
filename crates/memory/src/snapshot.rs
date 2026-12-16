//! 版本化二进制记忆快照(规格 4.11)。
//!
//! 快照只编码**可持久化状态**:修订号、整理代次、按作用域分组的稳定事件、
//! 墓碑表与防重放表。派生证据与只读索引不落盘,恢复时按确定性顺序重建。
//!
//! 线格式固定为小端:
//!
//! ```text
//! magic[8] version:u16 flags:u16 payload_len:u32 payload checksum:u64
//! payload = revision:u64 body
//! ```
//!
//! `checksum` 是 FNV-1a 64,覆盖除自身以外的全部字节。解码严格拒绝坏魔数、
//! 不支持的版本、截断、长度不符、校验和失败与结构损坏,只用 [`Result`]
//! 返回错误,绝不 panic。
//!
//! **崩溃恢复铁律**:[`DecodedSnapshot::recover`] 先应用全部墓碑,再重建
//! 只读索引;墓碑永远优先于普通事件。

use std::collections::{BTreeMap, BTreeSet};

use crate::consolidate::{
    Consolidator, ConsolidatorState, MAX_FACTS_PER_EVENT, MAX_REPLAY_IDS, MAX_TEXT_CHARS,
    MemoryFact, RecoveryReport, StableEvent, Tombstones,
};
use crate::event::{CommitId, MemoryRevision, MemoryScope, ScopeId};

/// 快照魔数。
pub const SNAPSHOT_MAGIC: [u8; 8] = *b"LYMEMSNP";
/// 独立墓碑文件魔数。
pub const TOMBSTONE_MAGIC: [u8; 8] = *b"LYMEMTMB";
/// 当前线格式版本。
pub const FORMAT_VERSION: u16 = 1;

const HEADER_LEN: usize = 8 + 2 + 2 + 4;
const CHECKSUM_LEN: usize = 8;
const MAX_PAYLOAD_BYTES: usize = 32 * 1024 * 1024;
const MAX_SCOPES: usize = 4096;
const MAX_EVENTS: usize = MAX_REPLAY_IDS;
const MAX_STRING_BYTES: usize = MAX_TEXT_CHARS * 4;
const MAX_TOMBSTONE_WORDS: usize = 65_536;

/// 快照编解码错误。只表达拒绝原因,不含任何原文。
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum SnapshotError {
    /// 魔数不匹配(不是记忆快照)。
    BadMagic,
    /// 版本号不受支持。
    UnsupportedVersion(u16),
    /// 数据被截断。
    Truncated,
    /// 长度字段与实际数据不符。
    LengthMismatch,
    /// 完整性校验和失败(内容被篡改或写盘不完整)。
    ChecksumMismatch,
    /// 结构损坏:标签、UTF-8、计数或身份非法。
    Malformed,
    /// 计数超过硬上限,拒绝继续分配。
    TooLarge,
}

/// FNV-1a 64 位校验和。只用于检测损坏,不作密码学用途。
pub fn checksum64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |state, &byte| {
        (state ^ u64::from(byte)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

/// 编码完整快照。对同一状态输出逐字节确定。
pub fn encode_snapshot(state: &ConsolidatorState) -> Vec<u8> {
    let mut payload = Writer::new();
    payload.u64(state.revision.0);
    encode_state_body(&mut payload, state);
    seal(SNAPSHOT_MAGIC, &payload.bytes)
}

fn encode_state_body(writer: &mut Writer, state: &ConsolidatorState) {
    writer.u64(state.epoch);

    let mut by_scope: BTreeMap<MemoryScope, Vec<&StableEvent>> = BTreeMap::new();
    for event in state.events.values() {
        by_scope.entry(event.scope).or_default().push(event);
    }
    writer.u32(by_scope.len() as u32);
    for (scope, mut events) in by_scope {
        events.sort_by_key(|event| event.commit);
        writer.scope(scope);
        writer.u32(events.len() as u32);
        for event in events {
            writer.commit(event.commit);
            writer.u64(event.session);
            writer.u64(event.at);
            writer.u64(event.seq);
            writer.u64(event.epoch);
            writer.bool(event.continuity_proven);
            writer.u32(event.facts.len() as u32);
            for fact in &event.facts {
                writer.fact(fact);
            }
        }
    }

    encode_tombstones_body(writer, &state.tombstones);

    writer.u32(state.replay.len() as u32);
    for commit in &state.replay {
        writer.commit(*commit);
    }
}

/// 一行快照的原始解码结果;尚未应用墓碑,也尚未重建索引。
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct DecodedSnapshot {
    state: ConsolidatorState,
}

impl DecodedSnapshot {
    /// 快照头里记录的修订号。
    pub const fn revision(&self) -> MemoryRevision {
        self.state.revision
    }

    /// 原始状态(未应用墓碑、未重建索引)。
    pub const fn state(&self) -> &ConsolidatorState {
        &self.state
    }

    /// 取出原始状态。
    pub fn into_state(self) -> ConsolidatorState {
        self.state
    }

    /// 恢复入口:**先应用全部墓碑,再重建只读索引**。
    pub fn recover(self) -> (Consolidator, RecoveryReport) {
        self.state.recover()
    }
}

/// 解码快照。严格校验魔数、版本、长度、校验和与结构。
pub fn decode_snapshot(bytes: &[u8]) -> Result<DecodedSnapshot, SnapshotError> {
    let payload = open(SNAPSHOT_MAGIC, bytes)?;
    let mut reader = Reader::new(payload);
    let revision = MemoryRevision(reader.u64()?);
    let epoch = reader.u64()?;

    let scope_count = reader.count(MAX_SCOPES)?;
    let mut events: BTreeMap<CommitId, StableEvent> = BTreeMap::new();
    let mut sequences: BTreeSet<u64> = BTreeSet::new();
    for _ in 0..scope_count {
        let scope = reader.scope()?;
        let event_count = reader.count(MAX_EVENTS)?;
        for _ in 0..event_count {
            let commit = reader.commit()?;
            let session = reader.u64()?;
            let at = reader.u64()?;
            let seq = reader.u64()?;
            let event_epoch = reader.u64()?;
            let continuity_proven = reader.bool()?;
            let fact_count = reader.count(MAX_FACTS_PER_EVENT)?;
            if fact_count == 0 || event_epoch > epoch {
                return Err(SnapshotError::Malformed);
            }
            let mut facts = Vec::with_capacity(fact_count);
            for _ in 0..fact_count {
                facts.push(reader.fact()?);
            }
            let mut event = StableEvent::new(commit, session, scope, at, facts);
            event.seq = seq;
            event.epoch = event_epoch;
            event.continuity_proven = continuity_proven;
            if !event.is_valid() || !sequences.insert(seq) {
                return Err(SnapshotError::Malformed);
            }
            if events.insert(commit, event).is_some() {
                return Err(SnapshotError::Malformed);
            }
        }
    }

    let tombstones = decode_tombstones_body(&mut reader)?;
    let replay_count = reader.count(MAX_REPLAY_IDS)?;
    let mut replay = BTreeSet::new();
    for _ in 0..replay_count {
        replay.insert(reader.commit()?);
    }
    if !reader.is_empty() {
        return Err(SnapshotError::Malformed);
    }
    if tombstones.clear_epoch() > epoch {
        return Err(SnapshotError::Malformed);
    }

    Ok(DecodedSnapshot {
        state: ConsolidatorState {
            revision,
            epoch,
            events,
            tombstones,
            replay,
        },
    })
}

/// 编码独立墓碑表(带自己的魔数与校验和)。
pub fn encode_tombstones(tombstones: &Tombstones) -> Vec<u8> {
    let mut payload = Writer::new();
    encode_tombstones_body(&mut payload, tombstones);
    seal(TOMBSTONE_MAGIC, &payload.bytes)
}

/// 解码独立墓碑表。
pub fn decode_tombstones(bytes: &[u8]) -> Result<Tombstones, SnapshotError> {
    let payload = open(TOMBSTONE_MAGIC, bytes)?;
    let mut reader = Reader::new(payload);
    let tombstones = decode_tombstones_body(&mut reader)?;
    if !reader.is_empty() {
        return Err(SnapshotError::Malformed);
    }
    Ok(tombstones)
}

fn encode_tombstones_body(writer: &mut Writer, tombstones: &Tombstones) {
    let revoked = tombstones.revoked_commits();
    writer.u32(revoked.len() as u32);
    for commit in revoked {
        writer.commit(*commit);
    }

    let words = tombstones.deleted_words();
    writer.u32(words.len() as u32);
    for (scope, entries) in words {
        writer.scope(*scope);
        writer.u32(entries.len() as u32);
        for (word, watermark) in entries {
            writer.string(word);
            writer.u64(*watermark);
        }
    }

    let scopes = tombstones.deleted_scopes();
    writer.u32(scopes.len() as u32);
    for (scope, watermark) in scopes {
        writer.scope(*scope);
        writer.u64(*watermark);
    }

    writer.u64(tombstones.clear_epoch());
}

fn decode_tombstones_body(reader: &mut Reader<'_>) -> Result<Tombstones, SnapshotError> {
    let mut tombstones = Tombstones::default();

    let revoked_count = reader.count(MAX_REPLAY_IDS)?;
    for _ in 0..revoked_count {
        tombstones.record_revoke(reader.commit()?);
    }

    let word_scope_count = reader.count(MAX_SCOPES)?;
    let mut deleted_word_total = 0usize;
    for _ in 0..word_scope_count {
        let scope = reader.scope()?;
        let word_count = reader.count(MAX_TOMBSTONE_WORDS)?;
        deleted_word_total = deleted_word_total.saturating_add(word_count);
        if deleted_word_total > MAX_TOMBSTONE_WORDS {
            return Err(SnapshotError::TooLarge);
        }
        for _ in 0..word_count {
            let word = reader.string()?;
            let watermark = reader.u64()?;
            if word.is_empty() {
                return Err(SnapshotError::Malformed);
            }
            tombstones.record_deleted_word(scope, &word, watermark);
        }
    }

    let scope_count = reader.count(MAX_SCOPES)?;
    for _ in 0..scope_count {
        let scope = reader.scope()?;
        let watermark = reader.u64()?;
        tombstones.record_deleted_scope(scope, watermark);
    }

    tombstones.set_clear_epoch(reader.u64()?);
    Ok(tombstones)
}

fn seal(magic: [u8; 8], payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(HEADER_LEN + payload.len() + CHECKSUM_LEN);
    out.extend_from_slice(&magic);
    out.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    out.extend_from_slice(&0u16.to_le_bytes());
    out.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    out.extend_from_slice(payload);
    let checksum = checksum64(&out);
    out.extend_from_slice(&checksum.to_le_bytes());
    out
}

fn open(magic: [u8; 8], bytes: &[u8]) -> Result<&[u8], SnapshotError> {
    if bytes.len() < HEADER_LEN + CHECKSUM_LEN {
        return Err(SnapshotError::Truncated);
    }
    if bytes[..8] != magic[..] {
        return Err(SnapshotError::BadMagic);
    }
    let version = u16::from_le_bytes([bytes[8], bytes[9]]);
    if version != FORMAT_VERSION {
        return Err(SnapshotError::UnsupportedVersion(version));
    }
    let flags = u16::from_le_bytes([bytes[10], bytes[11]]);
    if flags != 0 {
        return Err(SnapshotError::Malformed);
    }
    let payload_len = u32::from_le_bytes([bytes[12], bytes[13], bytes[14], bytes[15]]) as usize;
    if payload_len > MAX_PAYLOAD_BYTES {
        return Err(SnapshotError::TooLarge);
    }
    let expected = HEADER_LEN + payload_len + CHECKSUM_LEN;
    if bytes.len() < expected {
        return Err(SnapshotError::Truncated);
    }
    if bytes.len() > expected {
        return Err(SnapshotError::LengthMismatch);
    }
    let stored = u64::from_le_bytes(
        bytes[expected - CHECKSUM_LEN..expected]
            .try_into()
            .map_err(|_| SnapshotError::Truncated)?,
    );
    if checksum64(&bytes[..expected - CHECKSUM_LEN]) != stored {
        return Err(SnapshotError::ChecksumMismatch);
    }
    Ok(&bytes[HEADER_LEN..HEADER_LEN + payload_len])
}

struct Writer {
    bytes: Vec<u8>,
}

impl Writer {
    fn new() -> Self {
        Self { bytes: Vec::new() }
    }

    fn u8(&mut self, value: u8) {
        self.bytes.push(value);
    }

    fn u32(&mut self, value: u32) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn u64(&mut self, value: u64) {
        self.bytes.extend_from_slice(&value.to_le_bytes());
    }

    fn bool(&mut self, value: bool) {
        self.u8(u8::from(value));
    }

    fn string(&mut self, value: &str) {
        self.u32(value.len() as u32);
        self.bytes.extend_from_slice(value.as_bytes());
    }

    fn scope(&mut self, scope: MemoryScope) {
        match scope {
            MemoryScope::Global => self.u8(0),
            MemoryScope::Domain(id) => {
                self.u8(1);
                self.u64(id.0);
            }
            MemoryScope::Session(session) => {
                self.u8(2);
                self.u64(session);
            }
        }
    }

    fn commit(&mut self, commit: CommitId) {
        self.u64(commit.instance);
        self.u64(commit.counter);
    }

    fn fact(&mut self, fact: &MemoryFact) {
        match fact {
            MemoryFact::Word { key, word } => {
                self.u8(0);
                self.string(key);
                self.string(word);
            }
            MemoryFact::Sentence { key, text } => {
                self.u8(1);
                self.string(key);
                self.string(text);
            }
            MemoryFact::Constructed { text } => {
                self.u8(2);
                self.string(text);
            }
            MemoryFact::Transition { previous, next } => {
                self.u8(3);
                self.string(previous);
                self.string(next);
            }
            MemoryFact::Raw { typed, word } => {
                self.u8(4);
                self.string(typed);
                self.string(word);
            }
            MemoryFact::English { word } => {
                self.u8(5);
                self.string(word);
            }
            MemoryFact::Mixed { text } => {
                self.u8(6);
                self.string(text);
            }
            MemoryFact::Correction { key, word } => {
                self.u8(7);
                self.string(key);
                self.string(word);
            }
        }
    }
}

struct Reader<'a> {
    bytes: &'a [u8],
    at: usize,
}

impl<'a> Reader<'a> {
    fn new(bytes: &'a [u8]) -> Self {
        Self { bytes, at: 0 }
    }

    fn is_empty(&self) -> bool {
        self.at == self.bytes.len()
    }

    fn take(&mut self, length: usize) -> Result<&'a [u8], SnapshotError> {
        let end = self
            .at
            .checked_add(length)
            .ok_or(SnapshotError::Truncated)?;
        let slice = self
            .bytes
            .get(self.at..end)
            .ok_or(SnapshotError::Truncated)?;
        self.at = end;
        Ok(slice)
    }

    fn u8(&mut self) -> Result<u8, SnapshotError> {
        Ok(self.take(1)?[0])
    }

    fn u32(&mut self) -> Result<u32, SnapshotError> {
        let bytes = self.take(4)?;
        Ok(u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
    }

    fn u64(&mut self) -> Result<u64, SnapshotError> {
        let bytes = self.take(8)?;
        let mut array = [0u8; 8];
        array.copy_from_slice(bytes);
        Ok(u64::from_le_bytes(array))
    }

    fn bool(&mut self) -> Result<bool, SnapshotError> {
        match self.u8()? {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(SnapshotError::Malformed),
        }
    }

    fn count(&mut self, max: usize) -> Result<usize, SnapshotError> {
        let count = self.u32()? as usize;
        if count > max {
            return Err(SnapshotError::TooLarge);
        }
        Ok(count)
    }

    fn string(&mut self) -> Result<String, SnapshotError> {
        let length = self.count(MAX_STRING_BYTES)?;
        let bytes = self.take(length)?;
        let text = std::str::from_utf8(bytes).map_err(|_| SnapshotError::Malformed)?;
        if text.chars().count() > MAX_TEXT_CHARS {
            return Err(SnapshotError::TooLarge);
        }
        Ok(text.to_owned())
    }

    fn scope(&mut self) -> Result<MemoryScope, SnapshotError> {
        match self.u8()? {
            0 => Ok(MemoryScope::Global),
            1 => {
                let id = ScopeId(self.u64()?);
                if !id.is_assigned() {
                    return Err(SnapshotError::Malformed);
                }
                Ok(MemoryScope::Domain(id))
            }
            2 => Ok(MemoryScope::Session(self.u64()?)),
            _ => Err(SnapshotError::Malformed),
        }
    }

    fn commit(&mut self) -> Result<CommitId, SnapshotError> {
        let commit = CommitId {
            instance: self.u64()?,
            counter: self.u64()?,
        };
        if !commit.is_assigned() {
            return Err(SnapshotError::Malformed);
        }
        Ok(commit)
    }

    fn fact(&mut self) -> Result<MemoryFact, SnapshotError> {
        let fact = match self.u8()? {
            0 => MemoryFact::Word {
                key: self.string()?,
                word: self.string()?,
            },
            1 => MemoryFact::Sentence {
                key: self.string()?,
                text: self.string()?,
            },
            2 => MemoryFact::Constructed {
                text: self.string()?,
            },
            3 => MemoryFact::Transition {
                previous: self.string()?,
                next: self.string()?,
            },
            4 => MemoryFact::Raw {
                typed: self.string()?,
                word: self.string()?,
            },
            5 => MemoryFact::English {
                word: self.string()?,
            },
            6 => MemoryFact::Mixed {
                text: self.string()?,
            },
            7 => MemoryFact::Correction {
                key: self.string()?,
                word: self.string()?,
            },
            _ => return Err(SnapshotError::Malformed),
        };
        if !fact.is_valid() {
            return Err(SnapshotError::Malformed);
        }
        Ok(fact)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::consolidate::MAX_STABLE_QUEUE;
    use crate::event::{CommitId, ScopeId};

    const NOW: u64 = 1_900_000_000;

    fn commit(counter: u64) -> CommitId {
        CommitId {
            instance: 0xabc,
            counter,
        }
    }

    fn word_event(counter: u64, scope: MemoryScope, key: &str, word: &str) -> StableEvent {
        StableEvent::new(
            commit(counter),
            7,
            scope,
            NOW + counter,
            vec![MemoryFact::Word {
                key: key.to_owned(),
                word: word.to_owned(),
            }],
        )
    }

    fn state_with_facts() -> ConsolidatorState {
        let mut consolidator = Consolidator::new();
        consolidator.enqueue_stable(word_event(1, MemoryScope::Global, "ni", "你"));
        consolidator.enqueue_stable(word_event(
            2,
            MemoryScope::Domain(ScopeId(0x5eed)),
            "ni",
            "妮",
        ));
        consolidator.step(MAX_STABLE_QUEUE);
        consolidator.export_state()
    }

    fn recover_bytes(bytes: &[u8]) -> (Consolidator, RecoveryReport) {
        decode_snapshot(bytes).expect("快照应可解码").recover()
    }

    #[test]
    fn snapshot_roundtrip_preserves_state_exactly() {
        let state = state_with_facts();
        let bytes = encode_snapshot(&state);
        assert_eq!(bytes, encode_snapshot(&state), "编码必须逐字节确定");
        let decoded = decode_snapshot(&bytes).expect("正常快照应解码");
        assert_eq!(decoded.state(), &state);
        assert_eq!(decoded.revision(), state.revision);
        assert_eq!(encode_snapshot(decoded.state()), bytes);
    }

    #[test]
    fn bad_magic_version_truncation_and_tampering_are_rejected() {
        let state = state_with_facts();
        let bytes = encode_snapshot(&state);

        let mut bad_magic = bytes.clone();
        bad_magic[0] ^= 0xff;
        assert_eq!(decode_snapshot(&bad_magic), Err(SnapshotError::BadMagic));

        let mut bad_version = bytes.clone();
        bad_version[8] = 0xff;
        bad_version[9] = 0x00;
        assert_eq!(
            decode_snapshot(&bad_version),
            Err(SnapshotError::UnsupportedVersion(0xff))
        );

        for cut in [0, 1, 8, 16, bytes.len() - 1] {
            assert_eq!(
                decode_snapshot(&bytes[..cut]),
                Err(SnapshotError::Truncated),
                "截断到 {cut} 字节必须被拒绝"
            );
        }

        let mut tampered = bytes.clone();
        let at = HEADER_LEN + 2;
        tampered[at] ^= 0x01;
        assert_eq!(
            decode_snapshot(&tampered),
            Err(SnapshotError::ChecksumMismatch)
        );

        let mut extended = bytes.clone();
        extended.push(0);
        assert_eq!(
            decode_snapshot(&extended),
            Err(SnapshotError::LengthMismatch)
        );
    }

    #[test]
    fn tombstones_are_applied_before_ordinary_events() {
        let mut state = state_with_facts();
        assert_eq!(state.events.len(), 2);
        state.tombstones.record_revoke(commit(1));
        state
            .tombstones
            .record_deleted_word(MemoryScope::Domain(ScopeId(0x5eed)), "妮", u64::MAX);

        let restored = recover_bytes(&encode_snapshot(&state));
        let (consolidator, report) = restored;
        assert_eq!(report.revoked_events, 1);
        let snapshot = consolidator.snapshot();
        assert!(
            snapshot.global().words("ni").is_empty(),
            "已被提交墓碑撤回的词条绝不能复活"
        );
        assert!(
            snapshot.domain(ScopeId(0x5eed)).is_none(),
            "按词条删除的分域事实也必须先被墓碑否决"
        );
        assert_eq!(consolidator.event_count(), 1);
    }

    #[test]
    fn clear_epoch_tombstone_beats_surviving_events() {
        let mut state = state_with_facts();
        state
            .tombstones
            .set_clear_epoch(state.epoch.saturating_add(1));
        state.epoch = state.tombstones.clear_epoch();
        let (consolidator, report) = recover_bytes(&encode_snapshot(&state));
        assert_eq!(report.revoked_events, 0);
        assert_eq!(report.stale_events, 2, "旧代次事件必须先被墓碑否决");
        assert!(consolidator.snapshot().is_empty());

        // 模拟墓碑文件比快照更新:快照仍是旧代次,合并墓碑后才应用。
        let mut raw = decode_snapshot(&encode_snapshot(&state_with_facts()))
            .unwrap()
            .into_state();
        let mut newer = Tombstones::default();
        newer.set_clear_epoch(raw.epoch.saturating_add(1));
        raw.tombstones.merge(&newer);
        let report = raw.apply_tombstones();
        assert_eq!(report.stale_events, 2);
        assert!(raw.events.is_empty());
    }

    #[test]
    fn malformed_body_is_rejected_even_with_valid_checksum() {
        // 手工构造只含结构错误的载荷,重新封口使其校验和正确。
        let mut payload = Writer::new();
        payload.u64(0); // revision
        payload.u64(0); // epoch
        payload.u32(1); // scope count
        payload.scope(MemoryScope::Global);
        payload.u32(1); // event count
        payload.commit(commit(1));
        payload.u64(7); // session
        payload.u64(NOW); // at
        payload.u64(1); // seq
        payload.u64(0); // epoch
        payload.bool(true);
        payload.u32(0); // 非法:事件没有事实
        payload.u32(0); // revoked
        payload.u32(0); // word scopes
        payload.u32(0); // deleted scopes
        payload.u64(0); // clear epoch
        payload.u32(0); // replay
        assert_eq!(
            decode_snapshot(&seal(SNAPSHOT_MAGIC, &payload.bytes)),
            Err(SnapshotError::Malformed)
        );
    }

    #[test]
    fn standalone_tombstones_roundtrip_and_reject_bad_input() {
        let mut tombstones = Tombstones::default();
        tombstones.record_revoke(commit(9));
        tombstones.record_deleted_word(MemoryScope::Domain(ScopeId(3)), "秘密", 7);
        tombstones.record_deleted_scope(MemoryScope::Session(4), 9);
        tombstones.set_clear_epoch(2);

        let bytes = encode_tombstones(&tombstones);
        assert_eq!(decode_tombstones(&bytes).unwrap(), tombstones);
        assert_eq!(
            decode_tombstones(&bytes[..bytes.len() - 1]),
            Err(SnapshotError::Truncated)
        );
        let mut bad = bytes;
        bad[0] ^= 0xff;
        assert_eq!(decode_tombstones(&bad), Err(SnapshotError::BadMagic));
    }

    #[test]
    fn recovery_rebuilds_indexes_from_tombstone_filtered_events() {
        let mut state = state_with_facts();
        state
            .tombstones
            .record_deleted_scope(MemoryScope::Domain(ScopeId(0x5eed)), u64::MAX);
        let (consolidator, _) = recover_bytes(&encode_snapshot(&state));
        let snapshot = consolidator.snapshot();
        assert_eq!(snapshot.global().words("ni")[0].word, "你");
        assert!(snapshot.domain(ScopeId(0x5eed)).is_none());
        assert_eq!(snapshot.domain_ids().count(), 0);
    }

    #[test]
    fn corrupt_payload_never_panics_on_arbitrary_prefixes() {
        let bytes = encode_snapshot(&state_with_facts());
        for cut in 0..bytes.len().min(40) {
            let _ = decode_snapshot(&bytes[..cut]);
        }
    }
}
