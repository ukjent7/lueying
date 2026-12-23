use super::*;
pub fn reusable(old: &str, new: &str, dependency: Dependency) -> usize {
    let common = old
        .bytes()
        .zip(new.bytes())
        .take_while(|(a, b)| a == b)
        .count();
    match dependency {
        Dependency::Causal => common,
        Dependency::RightKeys(r) => common.saturating_sub(r.into()),
        Dependency::WholeComposition => 0,
    }
}
#[derive(PartialEq, Eq)]
pub(crate) struct Snapshot {
    stamp: InputStamp,
    left: String,
    right: String,
    epoch: Epoch,
    profile: Option<ProfileId>,
}
impl Snapshot {
    pub fn new(q: &Query) -> Self {
        let mut stamp = q.stamp.clone();
        stamp.raw = "".into();
        stamp.cursor = 0;
        let (left, right) = if q.grant.context {
            (q.context.left.into(), q.context.right.into())
        } else {
            Default::default()
        };
        Self {
            stamp,
            left,
            right,
            epoch: q.profile.permission_epoch,
            profile: q.profile.index.map(|i| i.id),
        }
    }
}
