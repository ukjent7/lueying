//! ACP positions are measured on a live range, never inferred from an ACK.
use lueying_protocol::{
    CommitBatchMeta, CommitPart, WireWriteProof,
    v1::{Operation, RangePart},
};
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Anchor {
    pub context: usize,
    pub document: u64,
    pub revision: u64,
    pub anchor: u64,
    pub position: u32,
}
impl Anchor {
    pub fn applied(
        self,
        meta: CommitBatchMeta,
        parts: &[CommitPart],
        extent: (u32, u32),
        actual: &[u16],
    ) -> Option<Operation> {
        if parts.is_empty()
            || self.position != extent.0
            || usize::try_from(extent.1).ok()? != actual.len()
        {
            return None;
        }
        let mut result = Vec::new();
        let mut offset = 0usize;
        for (i, p) in parts.iter().enumerate() {
            let end = offset.checked_add(p.utf16_len as usize)?;
            if p.commit_id.instance != meta.incarnation
                || p.ordinal as usize != i
                || end == offset
                || !p
                    .text
                    .encode_utf16()
                    .eq(actual.get(offset..end)?.iter().copied())
            {
                return None;
            }
            result.push(RangePart {
                id: p.commit_id,
                ordinal: p.ordinal,
                utf16_len: p.utf16_len,
                status: WireWriteProof::Applied,
                document: self.document,
                anchor: self.anchor,
                revision: self.revision.checked_add(1)?,
                start: self.position.checked_add(offset as u32)?,
                end: self.position.checked_add(end as u32)?,
            });
            offset = end;
        }
        (offset == actual.len()).then_some(Operation::Applied {
            meta,
            parts: result,
        })
    }
}
#[cfg(windows)]
pub(crate) fn extent(range: &windows::Win32::UI::TextServices::ITfRange) -> Option<(u32, u32)> {
    use windows::{Win32::UI::TextServices::ITfRangeACP, core::Interface};
    let (mut start, mut len) = (0, 0);
    unsafe {
        range
            .cast::<ITfRangeACP>()
            .ok()?
            .GetExtent(&mut start, &mut len)
            .ok()?
    };
    Some((start.try_into().ok()?, len.try_into().ok()?))
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn acp_matrix() {
        let a = Anchor {
            context: 2,
            document: 3,
            anchor: 4,
            revision: 5,
            position: 9,
        };
        let meta = CommitBatchMeta {
            session: 1,
            incarnation: 2,
            focus_epoch: 3,
            batch_id: 4,
        };
        let parts = [
            CommitPart::new((2, 1).into(), "你", 0),
            CommitPart::new((2, 2).into(), "😀", 1),
        ];
        let text = "你😀".encode_utf16().collect::<Vec<_>>();
        let Some(Operation::Applied { parts: p, .. }) = a.applied(meta, &parts, (9, 3), &text)
        else {
            panic!()
        };
        assert_eq!((p[1].start, p[1].end, p[1].revision), (10, 12, 6));
        assert!(a.applied(meta, &parts, (10, 3), &text).is_none());
        assert!(a.applied(meta, &parts, (9, 2), &text[..2]).is_none());
        assert!(a.applied(meta, &parts, (9, 3), &[1, 2, 3]).is_none());
        assert!(
            a.applied(meta, &[parts[1].clone()], (9, 2), &text[1..])
                .is_none()
        );
    }
}
