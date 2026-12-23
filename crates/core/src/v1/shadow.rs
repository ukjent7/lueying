//! One pass over the already published legacy table. Never calls pick or solve.
use super::*;
use crate::{Candidate, Engine};
#[derive(Debug, PartialEq, Eq)]
pub enum Failure {
    Stamp,
    UnprovenCut(usize),
}
pub fn capture(engine: &Engine, stamp: InputStamp) -> Result<FrozenPage, Failure> {
    let (raw, cursor) = engine
        .composition()
        .map_or(("", 0), |c| (&*c.raw, c.cursor));
    if raw != &*stamp.raw || cursor != stamp.cursor || !raw.is_char_boundary(cursor) {
        return Err(Failure::Stamp);
    }
    let items = engine
        .candidates_detailed()
        .iter()
        .enumerate()
        .map(|(i, c)| adapt(&stamp, c, i, engine.learning).ok_or(Failure::UnprovenCut(i)))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(FrozenPage {
        stamp,
        next: None,
        first_len: items.len().min(engine.page_size()),
        items: items.into(),
    })
}
pub(super) fn adapt(s: &InputStamp, c: &Candidate, i: usize, learning: bool) -> Option<Action> {
    let raw = &s.raw;
    let display: TextId = c.text.as_str().into();
    let (mut end, mut policy) = (0, LearnPolicy::None);
    let effect = if let Some(cmd) = &c.action {
        Effect::Invoke(cmd.as_str().into())
    } else {
        for &(start, stop) in c.spans.get(..c.consume)? {
            if start >= stop
                || !raw.get(end..start)?.bytes().all(|b| b == b'\'')
                || raw.get(start..stop).is_none()
            {
                return None;
            }
            end = stop;
        }
        if end == 0 {
            return None;
        }
        end = raw.len() - raw[end..].trim_start_matches('\'').len();
        if learning && s.grant.learn {
            policy = crate::candidate_pool::learn_policy_of(c)
        }
        Effect::Write {
            cut: RawPos::new(raw, end)?,
            out: display.clone(),
        }
    };
    Some(Action {
        effect,
        display,
        canonical: Some(c.learning_text().into()),
        score: -(i as i64),
        evidence: vec![Evidence {
            raw: RawRange::new(raw, 0, end)?,
            align: AlignId(i as u64),
            typed: KeySeqId(i as u64),
            reading: None,
            scope: s.scope,
            source: SourceId(i as u64),
            tier: if c.pinned {
                Tier::Manual
            } else {
                Tier::Regular
            },
            ambiguous: c.merged_paths > 1,
            may_auto_commit: false,
        }],
        learn: vec![policy],
        quality: Quality {
            estimate: None,
            route: Route::Abstain,
            reason: Reason::Missing,
        },
        flags: Flags {
            exact: c.exact,
            pin: c.pinned.then_some(i as u32),
            ..Default::default()
        },
    })
}
