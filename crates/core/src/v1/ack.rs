use super::*;
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Proof {
    pub document: DocumentId,
    pub revision: Revision,
    pub anchor: AnchorId,
    pub start: u32,
    pub end: u32,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AppliedPart {
    pub ordinal: u32,
    pub commit_id: CommitId,
    pub utf16_len: u32,
    pub proof: Proof,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Receipt {
    pub instance: InstanceId,
    pub focus: FocusId,
    pub batch: BatchId,
    pub plan: PlanToken,
    pub parts: Vec<AppliedPart>,
    pub epoch: Epoch,
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Delta {
    pub commit: CommitId,
    pub canonical: TextId,
    /// Selected syllables with explicit boundaries, or the selected Latin word.
    pub canonical_key: TextId,
    /// A multi-edge long selection is a single phrase with stricter promotion.
    pub composed: bool,
    pub policy: LearnPolicy,
}
impl Delta {
    fn selected(s: &InputStamp, a: &Action, commit: CommitId) -> Option<Self> {
        if !s.grant.learn
            || !a.flags.exact
            || !a.valid(s)
            || !matches!(a.effect, Effect::Write { .. })
            || a.evidence
                .iter()
                .any(|e| e.ambiguous || e.tier != Tier::Regular)
        {
            return None;
        }
        let canonical = a.canonical.as_ref()?;
        let policy = *a.learn.first()?;
        let canonical_key = match policy {
            LearnPolicy::Chinese => {
                let mut key = String::new();
                for row in a.chinese_alignment(s)? {
                    if !key.is_empty() {
                        key.push('\'');
                    }
                    key.push_str(&row.syllable);
                }
                key.into()
            }
            LearnPolicy::EnglishExplicit
                if a.learn.len() == 1 && canonical == &a.display && canonical.is_ascii() =>
            {
                canonical.clone()
            }
            // No whole mixed-key proof is currently produced. Never learn
            // selected subsegments independently or combine unlike policies.
            _ => return None,
        };
        Some(Self {
            commit,
            canonical: canonical.clone(),
            canonical_key,
            composed: a.evidence.len() > 1 && visible(canonical) > 2,
            policy,
        })
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Batch {
    receipt: Receipt,
    outputs: Vec<TextId>,
    delta: Vec<Delta>,
    before: InputStamp,
}
impl Batch {
    pub fn expected(&self) -> &Receipt {
        &self.receipt
    }
    pub fn outputs(&self) -> &[TextId] {
        &self.outputs
    }
    pub(super) fn build(
        s: &InputStamp,
        plan: PlanToken,
        a: Option<&Action>,
        out: TextId,
        space: bool,
    ) -> Result<Self, Stale> {
        let mut outputs = vec![out];
        if space {
            outputs.push(" ".into())
        }
        let mut start = s.utf16_pos;
        let mut parts = vec![];
        for (i, text) in outputs.iter().enumerate() {
            let utf16_len = u32::try_from(text.encode_utf16().count()).map_err(|_| Stale)?;
            let end = start.checked_add(utf16_len).ok_or(Stale)?;
            let proof = Proof {
                document: s.document,
                anchor: s.anchor,
                revision: Revision(s.revision.0.checked_add(1).ok_or(Stale)?),
                start,
                end,
            };
            let commit_id = CommitId(plan.generation.checked_mul(2).ok_or(Stale)? + i as u64);
            parts.push(AppliedPart {
                ordinal: i as u32,
                commit_id,
                utf16_len,
                proof,
            });
            start = end;
        }
        let delta = a
            .and_then(|a| Delta::selected(s, a, parts[0].commit_id))
            .into_iter()
            .collect();
        Ok(Self {
            before: s.clone(),
            receipt: Receipt {
                instance: s.instance,
                focus: s.focus,
                batch: BatchId(plan.generation),
                plan,
                parts,
                epoch: s.grant.epoch,
            },
            outputs,
            delta,
        })
    }
}
pub enum HostResult {
    Applied(Receipt),
    Partial,
    Cancelled,
    Unknown,
    EndFailed,
    Unproven,
}
#[derive(Debug, PartialEq, Eq)]
pub enum Recovery {
    Reprobe,
    NoPending,
}
#[derive(Clone, Debug)]
pub struct AppliedBatch(Batch);
impl AppliedBatch {
    pub fn receipt(&self) -> &Receipt {
        self.0.expected()
    }
}
/// Only the trusted host adapter may provide Applied. Older protocols have
/// no range evidence and must report Unproven, even on a length match.
pub fn verify(s: &mut Session, ack: HostResult, grant: Grant) -> Result<AppliedBatch, Recovery> {
    let b = s.pending.take().ok_or(Recovery::NoPending)?;
    if grant != s.stamp.grant
        || !grant.select
        || !matches!(ack,HostResult::Applied(ref r) if *r==b.receipt)
    {
        s.stamp = b.before;
        s.chain = Default::default();
        s.recovering = true;
        return Err(Recovery::Reprobe);
    }
    for (part, text) in b.receipt.parts.iter().zip(&b.outputs) {
        s.stamp.revision = part.proof.revision;
        s.stamp.utf16_pos = part.proof.end;
        if grant.context {
            // Losing an old boundary fails closed on an older snapshot.
            if s.chain.pending.len() == 128 {
                s.chain.base = s
                    .chain
                    .pending
                    .pop_front()
                    .map(|(proof, _)| (proof.revision, proof.end));
            }
            s.chain.pending.push_back((part.proof, text.clone()))
        }
    }
    Ok(AppliedBatch(b))
}
#[derive(Default)]
pub struct AnchorChain {
    base: Option<(Revision, u32)>,
    pending: std::collections::VecDeque<(Proof, TextId)>,
}
pub struct Snapshot<'a> {
    pub document: DocumentId,
    pub anchor: AnchorId,
    pub revision: Revision,
    pub end: u32,
    pub left: &'a str,
}
impl AnchorChain {
    pub(super) fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }
    /// Snapshot must end at the base or a proven segment boundary. Text
    /// equality alone cannot distinguish two consecutive identical commits.
    pub(super) fn context(&mut self, h: Snapshot) -> Option<String> {
        let mut left = h.left.to_owned();
        let Some((first, _)) = self.pending.front() else {
            return Some(left);
        };
        if first.document != h.document || first.anchor != h.anchor {
            return None;
        }
        let echoed = if self.base.map_or(
            first.start == h.end && h.revision.0.checked_add(1) == Some(first.revision.0),
            |b| b == (h.revision, h.end),
        ) {
            0
        } else {
            self.pending
                .iter()
                .position(|(p, _)| p.end == h.end && p.revision == h.revision)?
                + 1
        };
        self.base = Some((h.revision, h.end));
        self.pending.drain(..echoed);
        for (_, text) in &self.pending {
            left.push_str(text)
        }
        Some(left)
    }
}
#[derive(Debug, PartialEq, Eq)]
pub struct Reject;
/// One per connected writer instance. Bit zero is the high-water mark.
/// Fences advance without resetting the replay bitmap.
pub struct ProfileWriter {
    connection: ConnectionId,
    instance: InstanceId,
    profile: ProfileId,
    scope: Scope,
    grant: Grant,
    deletion: Epoch,
    high: u64,
    seen: u128,
}
impl ProfileWriter {
    pub fn new(s: &InputStamp) -> Self {
        Self {
            connection: s.connection,
            instance: s.instance,
            profile: s.profile,
            scope: s.scope,
            grant: s.grant,
            deletion: s.deletion,
            high: 0,
            seen: 0,
        }
    }
    pub fn fence(&mut self, grant: Grant, deletion: Epoch) -> Result<(), Reject> {
        if grant.epoch < self.grant.epoch
            || deletion < self.deletion
            || grant != self.grant && grant.epoch == self.grant.epoch
        {
            return Err(Reject);
        }
        self.grant = grant;
        self.deletion = deletion;
        Ok(())
    }
}
pub fn confirm(w: &mut ProfileWriter, checked: AppliedBatch) -> Result<Vec<Delta>, Reject> {
    let b = checked.0;
    let s = &b.before;
    if !w.grant.learn
        || s.grant != w.grant
        || s.connection != w.connection
        || s.instance != w.instance
        || s.profile != w.profile
        || s.scope != w.scope
        || s.deletion != w.deletion
    {
        return Err(Reject);
    }
    let id = b.receipt.batch.0;
    if id > w.high {
        let shift = id - w.high;
        w.seen = if shift >= 128 { 0 } else { w.seen << shift };
        w.high = id
    }
    let age = w.high - id;
    if age >= 128 || w.seen & (1 << age) != 0 {
        return Err(Reject);
    }
    w.seen |= 1 << age;
    Ok(b.delta)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::v1::{
        brain_stat::StatBrain, channel::Lexicon, profile::ConfirmContext, solver::CandidateEngine,
    };

    fn candidate(raw: &str, scheme: SchemeId, text: &str) -> (InputStamp, Action) {
        let mut lex = Lexicon::small(&[("ni", "你"), ("hao", "好"), ("ma", "吗")]);
        lex.add_pair(0, *b"ab", 1);
        lex.add_pair(0, *b"cd", 2);
        let mut settings = channel::Settings::default();
        settings.codes.insert('好', "k".into());
        let engine = CandidateEngine::new(
            lex,
            StatBrain {
                lm: None,
                calibration: Default::default(),
            },
            settings,
        );
        let assets = stage3::assets();
        let mut q = stage3::query(raw, &assets);
        q.stamp.scheme = scheme;
        q.scheme = scheme;
        q.grant.personal = true;
        q.stamp.grant = q.grant;
        let (keys, aux) = raw.split_once('`').unwrap_or((raw, ""));
        let mut a = engine
            .search(&q, keys, aux, false, false, solver::Ends::All)
            .into_iter()
            .find(|a| a.display.as_ref() == text && a.flags.exact)
            .unwrap();
        if visible(text) > 2 {
            // Exercise confirmation independently of production phrase scoring.
            a.quality.reason = Reason::HeuristicFirst;
        }
        (q.stamp, a)
    }

    fn applied(s: &InputStamp, actions: impl IntoIterator<Item = Action>) -> AppliedBatch {
        let mut session = Session::new(s.clone()).unwrap();
        session.install(project(s.clone(), actions, &[])).unwrap();
        let mut dispatcher = Dispatcher::default();
        let event = Event {
            request: RequestId(0),
            vk: 0,
            scan: 0,
            modifiers: 0,
            repeat: 1,
            origin: Origin::Keyboard,
            intent: Intent::Select(session.ticket(0).unwrap()),
        };
        dispatcher.enqueue(&session, event).unwrap();
        dispatcher.next(&mut session).unwrap().unwrap();
        let r = session.pending().unwrap().expected().clone();
        verify(&mut session, HostResult::Applied(r), s.grant).unwrap()
    }

    #[test]
    fn selected_reading_survives_layout_separators_aux_and_tail() {
        for (raw, scheme) in [
            ("nihao", 0),
            ("ni'hao", 0),
            ("nihao'ma", 0),
            ("nihao`k", 0),
            ("abcd", 1),
        ] {
            let (s, a) = candidate(raw, SchemeId(scheme), "你好");
            assert_eq!(a.learn, [LearnPolicy::Chinese; 2]);
            let batch = applied(&s, [a]);
            let mut writer = profile::ProfileWriter::new(&s);
            let ctx = ConfirmContext::explicit_word("wrong'key", 1, 100);
            let commit = batch.receipt().parts[0].commit_id;
            assert_eq!(
                writer
                    .apply_confirmed(batch.clone(), ctx.clone())
                    .unwrap()
                    .applied_facts,
                1
            );
            let saved = writer.export_backup();
            assert_eq!(saved.auto_facts.len(), 1);
            let fact = &saved.auto_facts[0];
            assert_eq!(fact.canonical_text, "你好");
            assert_eq!(fact.canonical_key, "ni'hao");
            assert_eq!(fact.kind, profile::AutoFactKind::Word);
            writer.revoke_commit(commit);
            assert!(writer.apply_confirmed(batch, ctx).is_err());
            assert_eq!(writer.auto_fact_count(), 0);
        }
    }

    #[test]
    fn composed_selection_is_one_reversible_phrase() {
        let (s, a) = candidate("nihaoma", SchemeId(0), "你好吗");
        let batch = applied(&s, [a]);
        let mut writer = profile::ProfileWriter::new(&s);
        let commit = batch.receipt().parts[0].commit_id;
        writer
            .apply_confirmed(batch, ConfirmContext::explicit_word("", 1, 100))
            .unwrap();
        let saved = writer.export_backup();
        assert_eq!(saved.auto_facts.len(), 1);
        let fact = &saved.auto_facts[0];
        assert_eq!(fact.canonical_key, "ni'hao'ma");
        assert_eq!(fact.kind, profile::AutoFactKind::Phrase);
        assert!(!fact.promoted);
        writer.revoke_commit(commit);
        assert_eq!(writer.auto_fact_count(), 0);
    }

    #[test]
    fn equivalent_word_and_character_paths_agree_or_abstain() {
        let (s, a) = candidate("nihao", SchemeId(0), "你好");
        for (syllable, end, expected) in [("ni", 2, 1), ("mi", 2, 0), ("ni", 1, 0)] {
            let mut word = a.clone();
            word.evidence.truncate(1);
            word.evidence[0].raw = RawRange::new("nihao", 0, 5).unwrap();
            word.learn.truncate(1);
            let word =
                super::super::tests::with_reading(word, "nihao", &[(syllable, end), ("hao", 5)]);
            for paths in [[a.clone(), word.clone()], [word, a.clone()]] {
                let batch = applied(&s, paths);
                assert_eq!(
                    confirm(&mut ProfileWriter::new(&s), batch).unwrap().len(),
                    expected
                );
            }
        }
    }

    #[test]
    fn missing_or_incompatible_proof_never_learns_a_partial_word() {
        let (s, good) = candidate("nihao", SchemeId(0), "你好");
        for case in 0..10 {
            let mut a = good.clone();
            let mut s = s.clone();
            match case {
                0 => a.evidence[1].reading = None,
                1 => a.evidence[1].ambiguous = true,
                2 => a.learn[1] = LearnPolicy::None,
                3 => a.learn[1] = LearnPolicy::EnglishExplicit,
                4 => a.evidence[0].tier = Tier::AuditedAlias,
                5 => a.evidence[1].typed = KeySeqId(0),
                6 => a.evidence[1].reading = a.evidence[0].reading.clone(),
                7 => s.scheme = SchemeId(1),
                8 => a.evidence[0].reading.as_mut().unwrap().aligned = None,
                _ => a.canonical = Some("拟好".into()),
            }
            let batch = applied(&s, [a]);
            assert!(
                confirm(&mut ProfileWriter::new(&s), batch)
                    .unwrap()
                    .is_empty(),
                "{case}"
            );
        }
        let mut revoked = ProfileWriter::new(&s);
        revoked
            .fence(
                Grant {
                    epoch: Epoch(1),
                    ..Default::default()
                },
                s.deletion,
            )
            .unwrap();
        assert!(confirm(&mut revoked, applied(&s, [good])).is_err());
    }
}
