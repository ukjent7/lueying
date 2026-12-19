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
    pub policy: LearnPolicy,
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
        let mut delta = vec![];
        if s.grant.learn
            && let Some(a) = a
            && matches!(a.effect, Effect::Write { .. })
            && let [policy] = a.learn.as_slice()
            && policy.learns()
            && !a.evidence.iter().any(|e| e.ambiguous)
            && let Some(canonical) = &a.canonical
        {
            delta.push(Delta {
                commit: parts[0].commit_id,
                canonical: canonical.clone(),
                policy: *policy,
            })
        }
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
