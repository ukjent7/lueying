use super::*;
use std::{cmp::Reverse, sync::Arc};

/// 候选上屏后写入哪个学习空间。
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Hash)]
pub enum LearnPolicy {
    /// 中文词与整句:按读音键学习。
    #[default]
    Chinese,
    /// 英文词:只按用户明确确认学习。
    EnglishExplicit,
    /// 中英文混合路径:只按用户明确确认学习。
    MixedExplicit,
    /// 不学习(表情、动作、形码、原样上屏等)。
    None,
}

impl LearnPolicy {
    /// 是否写用户词库。
    pub fn learns(self) -> bool {
        !matches!(self, Self::None)
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Estimate {
    good_bp: u16,
    junk_bp: u16,
    pub bucket: BucketId,
    pub calibration: Digest,
}
impl Estimate {
    pub fn new(good_bp: u16, junk_bp: u16, bucket: BucketId, calibration: Digest) -> Option<Self> {
        (u32::from(good_bp) + u32::from(junk_bp) <= 10000).then_some(Self {
            good_bp,
            junk_bp,
            bucket,
            calibration,
        })
    }
    pub fn good_bp(self) -> u16 {
        self.good_bp
    }
    pub fn junk_bp(self) -> u16 {
        self.junk_bp
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Route {
    Short,
    Pass,
    PassLater,
    Abstain,
    Explicit,
    Outside,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Reason {
    Short,
    Dictionary,
    DictionaryLater,
    Heuristic,
    HeuristicFirst,
    Calibrated,
    Missing,
    LowGood,
    HighJunk,
    OutOfDomain,
    Protected,
    Direct,
    /// Weaker match that yields to a wider band of short alternatives.
    DictionaryReserve,
}
impl Reason {
    pub(super) fn rejected(self) -> bool {
        matches!(self, Self::OutOfDomain | Self::LowGood | Self::HighJunk)
    }

    fn deferred_dictionary(self) -> bool {
        matches!(self, Self::DictionaryLater | Self::DictionaryReserve)
    }
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Quality {
    pub estimate: Option<Estimate>,
    pub route: Route,
    pub reason: Reason,
}
pub struct Threshold {
    pub bucket: BucketId,
    pub calibration: Digest,
    pub min_good: u16,
    pub max_junk: u16,
}

/// Compatibility shim for the search module.  Admission itself lives in the
/// shared quality contract so every producer uses identical thresholds.
pub(super) fn admission(est: Estimate, limits: &[Threshold]) -> (Route, Reason) {
    quality::admit(est, limits)
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ViewOp {
    Scroll(i32),
    Highlight(usize),
    Expand,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum ProfileOp {
    Pin,
    Delete,
    Demote,
}
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum Effect {
    Write { cut: RawPos, out: TextId },
    Literal,
    InsertPrediction(TextId),
    Invoke(CommandId),
    ChangeView(ViewOp),
    Manage(ProfileOp),
}
pub type EvidenceList = Vec<Evidence>;
pub type SegmentPolicies = Vec<LearnPolicy>;
#[derive(Clone, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Flags {
    pub exact: bool,
    pub pin: Option<u32>,
    pub continuable: bool,
    pub automatic: bool,
    pub lexical_dictionary: bool,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Action {
    pub effect: Effect,
    pub display: TextId,
    pub canonical: Option<TextId>,
    pub evidence: EvidenceList,
    pub learn: SegmentPolicies,
    pub score: i64,
    pub quality: Quality,
    pub flags: Flags,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FrozenPage {
    pub(crate) stamp: InputStamp,
    pub(crate) items: Arc<[Action]>,
    pub(crate) first_len: usize,
    pub(crate) next: Option<Cursor>,
}
impl FrozenPage {
    /// A scan can yield no matches and still have unread dictionary rows.
    pub fn next_reading(&self) -> Option<Cursor> {
        self.next
    }

    /// A sparse first window must not be backfilled from later alias pages.
    pub fn first_window(&self) -> &[Action] {
        &self.items[..self.first_len]
    }

    pub fn items(&self) -> &[Action] {
        &self.items
    }
    pub fn stamp(&self) -> &InputStamp {
        &self.stamp
    }
    pub fn rest(&self, index: usize) -> Option<&str> {
        self.items.get(index)?.rest(&self.stamp.raw)
    }
}
impl Action {
    pub fn cut(&self) -> Option<RawPos> {
        match self.effect {
            Effect::Write { cut, .. } => Some(cut),
            _ => None,
        }
    }
    pub fn rest<'a>(&self, raw: &'a str) -> Option<&'a str> {
        raw.get(self.cut()?.byte()..)
    }
    pub fn alias(&self) -> bool {
        self.evidence.iter().any(|e| e.tier == Tier::AuditedAlias)
    }

    // Compare attribution per character, independent of lexical edge grouping.
    // The graph owns the syllable boundaries. A separator or auxiliary suffix
    // can extend consumption, but can never supply a missing syllable.
    pub(super) fn chinese_alignment<'a>(
        &'a self,
        s: &InputStamp,
    ) -> Option<impl Iterator<Item = &'a AlignedChar>> {
        if !self.flags.exact
            || self.canonical.as_ref() != Some(&self.display)
            || self.learn.iter().any(|l| *l != LearnPolicy::Chinese)
        {
            return None;
        }
        let mut chars = self.display.chars();
        for e in &self.evidence {
            if e.ambiguous || e.tier != Tier::Regular || !matches!(e.source, SourceId(1 | 2)) {
                return None;
            }
            let proof = e.reading.as_ref()?.aligned.as_deref()?;
            if proof.scheme != s.scheme || proof.typed != e.typed {
                return None;
            }
            let rows = &proof.rows;
            let start = e.raw.start().byte();
            let mut end = start;
            for row in rows {
                if chars.next()? != row.ch || usize::from(row.end) <= end {
                    return None;
                }
                end = usize::from(row.end);
            }
            let suffix = s.raw.get(end..e.raw.end().byte())?.trim_start_matches('\'');
            if rows.is_empty()
                || e.typed != KeySeqId(channel::id(s.raw.get(start..end)?))
                || !(suffix.is_empty()
                    || e.raw.end().byte() == s.raw.len()
                        && suffix.strip_prefix('`').is_some_and(|aux| {
                            (1..=2).contains(&aux.len())
                                && aux.bytes().all(|b| b.is_ascii_lowercase())
                        }))
            {
                return None;
            }
        }
        if chars.next().is_some() {
            return None;
        }
        Some(self.evidence.iter().flat_map(|e| {
            e.reading
                .as_ref()
                .and_then(|r| r.aligned.as_ref())
                .map(|proof| proof.rows.as_ref())
                .unwrap_or_default()
        }))
    }

    fn same_chinese_alignment(&self, other: &Self, s: &InputStamp) -> bool {
        match (self.chinese_alignment(s), other.chinese_alignment(s)) {
            (Some(a), Some(b)) => a.eq(b),
            _ => false,
        }
    }

    /// A direct dictionary word has an independently authenticated lexical
    /// identity.  This includes its abbreviation spelling.  It is safe to
    /// expose this class without borrowing the phrase calibration table,
    /// whose labels describe composed text and are invalid when context
    /// changes.
    pub(super) fn trusted_lexical_long(&self) -> bool {
        self.flags.lexical_dictionary
            && visible(&self.display) > 2
            && !self.alias()
            && self.evidence.len() == 1
            && self.evidence[0].source == SourceId(2)
            && self.evidence[0].raw.start().byte() == 0
            && self.evidence[0].raw.end().byte() == self.cut().map_or(usize::MAX, |p| p.byte())
    }
    pub(super) fn composed_long(&self) -> bool {
        visible(&self.display) > 2
            && self.flags.exact
            && !self.alias()
            && self.evidence.len() > 1
            && self
                .evidence
                .iter()
                .all(|e| matches!(e.source, SourceId(1 | 2)) && e.may_auto_commit && !e.ambiguous)
    }
    pub fn valid(&self, s: &InputStamp) -> bool {
        if !s.grant.select
            || !s.raw.is_char_boundary(s.cursor)
            || self.evidence.is_empty()
            || self.evidence.len() != self.learn.len()
        {
            return false;
        }
        let mut end = 0;
        for e in &self.evidence {
            if e.raw.start().byte() != end
                || e.raw.slice(&s.raw).is_none()
                || matches!(self.effect, Effect::Write { .. }) && e.raw.start() == e.raw.end()
                || e.scope != s.scope
                || e.tier == Tier::Manual && !s.grant.personal
            {
                return false;
            }
            end = e.raw.end().byte();
        }
        match &self.effect {
            Effect::Write { cut, out } => {
                end > 0
                    && end == cut.byte()
                    && !s.raw[end..].starts_with('\'')
                    && out == &self.display
                    && !out.is_empty()
                    && match s.goal {
                        Goal::ToCut(pos) => {
                            pos.byte() > 0
                                && s.raw
                                    .get(pos.byte()..cut.byte())
                                    .is_some_and(|suffix| suffix.bytes().all(|b| b == b'\''))
                        }
                        Goal::Predict => false,
                        _ => true,
                    }
            }
            Effect::InsertPrediction(out) => {
                s.goal == Goal::Predict
                    && s.grant.context
                    && end == 0
                    && out == &self.display
                    && !out.is_empty()
            }
            Effect::Literal => self.display == s.raw,
            Effect::Invoke(_) => s.grant.extensions,
            Effect::Manage(_) => s.grant.manage,
            Effect::ChangeView(_) => true,
        }
    }
    fn classify_valid(&mut self, s: &InputStamp, limits: &[Threshold]) -> bool {
        let manual = self.flags.exact && self.evidence.iter().all(|e| e.tier == Tier::Manual);
        if !manual {
            self.flags.pin = None
        }
        let lookup = matches!(
            s.goal,
            Goal::Readings { .. } | Goal::BindReading { .. } | Goal::EnumerateReading
        );
        let direct = self.evidence.iter().all(|e| e.tier == Tier::Direct);
        if lookup && !manual && !direct && !self.alias() {
            return false;
        }
        let n = visible(&self.display);
        let (route, reason) = if manual || lookup {
            (Route::Explicit, Reason::Protected)
        } else if direct && s.goal == Goal::Code {
            (Route::Outside, Reason::Direct)
        } else if n == 0 {
            return false;
        } else if n <= 2 {
            (Route::Short, Reason::Short)
        } else if self.quality.reason.rejected() {
            (Route::Abstain, self.quality.reason)
        } else if let Some(rejection) = self
            .quality
            .estimate
            .map(|est| quality::admit(est, limits))
            .filter(|(route, _)| *route == Route::Abstain)
        {
            // A negative or foreign estimate vetoes even a lexical or LM proof.
            rejection
        } else if self.trusted_lexical_long() {
            if s.goal == Goal::Compose && self.rest(&s.raw) != Some("") {
                // A lexical proof covers only the consumed keys. It cannot
                // authorize space for a different, longer composition.
                if self.flags.exact && self.flags.continuable {
                    (Route::PassLater, Reason::DictionaryLater)
                } else {
                    (Route::Abstain, Reason::OutOfDomain)
                }
            } else if self.quality.reason.deferred_dictionary() {
                (Route::PassLater, self.quality.reason)
            } else {
                (Route::Pass, Reason::Dictionary)
            }
        } else if s.goal == Goal::Compose
            && (self.rest(&s.raw) != Some("") || self.evidence.len() > 1 && !self.composed_long())
        {
            (Route::Abstain, Reason::OutOfDomain)
        } else if matches!(
            self.quality.reason,
            Reason::HeuristicFirst | Reason::Heuristic
        ) && self.rest(&s.raw) == Some("")
            && self.composed_long()
        {
            if self.quality.reason == Reason::HeuristicFirst {
                (Route::Pass, Reason::HeuristicFirst)
            } else {
                (Route::PassLater, Reason::Heuristic)
            }
        } else if self.quality.estimate.is_some() {
            // A calibration bucket establishes display quality, not the
            // independent lead required for a composed space action.
            if s.goal == Goal::Compose {
                (Route::PassLater, Reason::Calibrated)
            } else {
                (Route::Pass, Reason::Calibrated)
            }
        } else {
            (Route::Abstain, Reason::Missing)
        };
        self.quality.route = route;
        self.quality.reason = reason;
        self.flags.automatic &= n <= 2
            && !lookup
            && !self.alias()
            && self
                .evidence
                .iter()
                .all(|e| e.may_auto_commit && !e.ambiguous);
        route != Route::Abstain
    }
}
pub(super) fn classified(
    mut a: Action,
    stamp: &InputStamp,
    limits: &[Threshold],
) -> Option<Action> {
    if !a.valid(stamp) || !matches!(a.effect, Effect::Write { .. } | Effect::InsertPrediction(_)) {
        return None;
    }
    if !a.classify_valid(stamp, limits) {
        a.quality.route = Route::Abstain;
    }
    Some(a)
}

pub(super) fn comparator(gate: bool) -> impl Fn(&Action, &Action) -> std::cmp::Ordering + Copy {
    let rank = move |a: &Action| {
        let lexical = a.trusted_lexical_long();
        (
            // Rejected lexical paths participate only in attribution.
            gate && lexical && a.quality.route == Route::Abstain,
            a.alias(),
            a.flags.pin.is_none(),
            a.flags.pin,
            Reverse(a.score),
            // Prefer lexical evidence on a tie. Independent admission for
            // a complete word is resolved per effect below.
            !lexical,
            !a.flags.exact,
            Reverse(a.cut()),
        )
    };
    move |a: &Action, b: &Action| {
        rank(a)
            .cmp(&rank(b))
            .then_with(|| a.canonical.cmp(&b.canonical))
            .then_with(|| a.evidence[0].source.cmp(&b.evidence[0].source))
            .then_with(|| a.display.cmp(&b.display))
            // On an otherwise identical rank prefer an admitted path and
            // resolve conflicting space permissions conservatively.
            .then_with(|| {
                let tie = |a: &Action| {
                    (
                        a.quality.route == Route::Abstain,
                        a.quality.route == Route::Pass,
                        a.quality,
                    )
                };
                tie(a).cmp(&tie(b))
            })
            .then_with(|| a.evidence.cmp(&b.evidence))
            .then_with(|| a.flags.cmp(&b.flags))
            .then_with(|| {
                a.learn
                    .iter()
                    .map(|p| *p as u8)
                    .cmp(b.learn.iter().map(|p| *p as u8))
            })
    }
}
/// Input is trusted channel evidence. Never trust a producer's prior route.
pub fn project(
    stamp: InputStamp,
    input: impl IntoIterator<Item = Action>,
    limits: &[Threshold],
) -> FrozenPage {
    project_inner(stamp, input, limits, true)
}
pub(super) fn project_inner(
    stamp: InputStamp,
    input: impl IntoIterator<Item = Action>,
    limits: &[Threshold],
    gate: bool,
) -> FrozenPage {
    assert!(gate || cfg!(test));
    let mut ranked: Vec<_> = input
        .into_iter()
        .filter_map(|a| classified(a, &stamp, limits))
        .collect();
    let compare = comparator(gate);
    ranked.sort_by(compare);
    let mut rerank = false;
    let mut pool: Vec<Action> = vec![];
    let mut seen = std::collections::HashMap::<Effect, usize>::new();
    for mut a in ranked {
        if let Some(i) = seen.get(&a.effect) {
            let old = &mut pool[*i];
            // A segmentation of the same write cannot downgrade an exact
            // word to a phrase. Keep the word's own rank and evidence.
            // Deferred words can only replace rejected paths; explicit
            // choices and higher-ranked words retain their own verdict.
            if a.quality.route != Route::Abstain
                && a.trusted_lexical_long()
                && (old.quality.route == Route::Abstain
                    || stamp.goal == Goal::Compose
                        && a.flags.exact
                        && a.quality.route == Route::Pass
                        && matches!(old.quality.route, Route::Pass | Route::PassLater)
                        && !old.trusted_lexical_long())
            {
                std::mem::swap(old, &mut a);
                rerank = true;
            }
            if (old.evidence != a.evidence || old.canonical != a.canonical || old.learn != a.learn)
                && (!old.trusted_lexical_long() || stamp.grant.learn && a.flags.exact && !a.alias())
            {
                // Admission remains independent of attribution. Even a trusted
                // dictionary word cannot resolve two conflicting exact readings.
                old.flags.automatic = false;
                if old.same_chinese_alignment(&a, &stamp) {
                    continue;
                }
                for e in &mut old.evidence {
                    e.ambiguous = true
                }
                old.learn.fill(LearnPolicy::None);
            }
        } else {
            seen.insert(a.effect.clone(), pool.len());
            pool.push(a)
        }
    }
    // Classify the winning explanation. A weaker duplicate must not lend
    // its confidence to a rejected action.
    if gate {
        pool.retain(|a| a.quality.route != Route::Abstain);
    }
    if rerank {
        pool.sort_by(compare);
    }
    // Build the ordinary window first. A composition may replace one
    // unreserved short slot, never a dictionary word, pin or fallback.
    let is_phrase = |a: &Action| {
        matches!(a.quality.route, Route::Pass | Route::PassLater)
            && (stamp.goal == Goal::Compose || a.evidence.len() > 1)
            && !a.alias()
            && !a.trusted_lexical_long()
    };
    let deferred_word =
        |a: &Action| a.quality.route == Route::PassLater && a.trusted_lexical_long();
    // Set deferred words aside before selecting the space fallback.
    // No second ordinary pool is needed, including on full spelling pages.
    let mut deferred: Vec<_> = pool.extract_if(.., |a| deferred_word(a)).collect();
    // A prefix cannot consume the only secondary dictionary slot ahead
    // of a complete word. Keep score order within each class.
    deferred.sort_by_key(|a| a.rest(&stamp.raw) != Some(""));
    let fallback = pool.iter().position(|a| !a.alias() && !is_phrase(a));
    // A first-qualified composition may anchor a sparse page when
    // there is no ordinary fallback. A later-only one may never do so.
    let anchor = fallback.or_else(|| {
        pool.iter()
            .position(|a| is_phrase(a) && a.quality.route == Route::Pass)
    });
    if let Some(j) = anchor
        && !deferred.is_empty()
    {
        use super::solver::policy::V1Policy;
        // Compare shorts at the same cut. Their suffix costs make a
        // direct score comparison with a complete word misleading.
        let gap = if deferred
            .iter()
            .any(|a| a.quality.reason == Reason::DictionaryReserve)
        {
            V1Policy::INITIAL_RESERVE_GAP
        } else {
            V1Policy::INITIAL_SHORT_GAP
        };
        let short = |a: &Action| !a.alias() && a.quality.route == Route::Short;
        // Protect a distinct leading group, not a flat list of ties.
        // Compare adjacent alternatives consuming the same input: a
        // reserved single-character fallback can be far below all pairs.
        let mut shorts = pool.iter().enumerate().filter(|(_, a)| short(a));
        let mut end = j;
        if let Some((k, best)) = shorts.next() {
            let mut previous = (k, best);
            for (index, next) in shorts.filter(|(_, a)| a.cut() == best.cut()).take(5) {
                if previous.1.score.saturating_sub(next.score) >= V1Policy::INITIAL_SHORT_GAP {
                    end = end.max(previous.0);
                    break;
                }
                if best.score.saturating_sub(next.score) > gap {
                    break;
                }
                previous = (index, next);
            }
        }
        pool.splice(end + 1..end + 1, deferred);
    } else if !gate {
        pool.extend(deferred);
    }
    if gate && anchor.is_none() {
        pool.retain(|a| a.quality.route != Route::PassLater);
    }
    let mut chosen = vec![false; pool.len()];
    let mut slots = 5;
    if let Some(i) = fallback {
        chosen[i] = true;
        slots -= 1;
    }
    for (i, a) in pool.iter().enumerate() {
        if slots > 0 && !chosen[i] && !a.alias() && a.flags.pin.is_some() {
            chosen[i] = true;
            slots -= 1
        }
    }
    let prefix = |a: &Action| a.rest(&stamp.raw).is_some_and(|r| !r.is_empty());
    let mut used = vec![];
    for n in [2, 1] {
        if let Some((i, a)) = pool
            .iter()
            .enumerate()
            .filter(|(_, a)| {
                !a.alias() && prefix(a) && visible(&a.display) == n && !used.contains(&a.cut())
            })
            .min_by_key(|(i, a)| (!chosen[*i], !a.flags.exact, !a.flags.continuable, *i))
        {
            used.push(a.cut());
            if !chosen[i] && slots > 0 {
                chosen[i] = true;
                slots -= 1
            }
        }
    }
    if slots > 0
        && let Some(i) = pool.iter().position(Action::alias)
    {
        chosen[i] = true;
        slots -= 1
    }
    let mut replaceable = None;
    let mut deferred_taken = 0;
    let mut reserve_pair = false;
    for (i, a) in pool.iter().enumerate() {
        if deferred_word(a) {
            // Only a pair of complete, high-frequency reserve actions
            // may share secondary slots. Pins and short cuts were secured above.
            let reserve = a.quality.reason == Reason::DictionaryReserve && !prefix(a);
            if anchor.is_none()
                || deferred_taken > 0 && !(deferred_taken == 1 && reserve_pair && reserve)
            {
                continue;
            }
            deferred_taken += 1;
            reserve_pair = reserve;
        }
        if slots > 0 && !chosen[i] && !a.alias() && !is_phrase(a) {
            chosen[i] = true;
            slots -= 1;
            if a.quality.route == Route::Short {
                replaceable = Some(i);
            }
        }
    }
    if let Some(i) = pool
        .iter()
        .position(|a| is_phrase(a) && (a.quality.route == Route::Pass || fallback.is_some()))
    {
        if slots > 0 {
            slots -= 1;
            chosen[i] = true;
        } else if let Some(j) = replaceable {
            chosen[j] = false;
            chosen[i] = true;
        }
    }
    // Different legal cuts are distinct selectable effects. On a full
    // Compose window spend a redundant short slot on a different surface
    // when possible. Keep the other cut (and its own ticket) on later pages.
    if gate && stamp.goal == Goal::Compose && slots == 0 {
        let mut shown: Vec<_> = chosen
            .iter()
            .enumerate()
            .filter_map(|(i, &take)| take.then_some(i))
            .collect();
        for k in 1..shown.len() {
            let i = shown[k];
            if pool[i].quality.route != Route::Short
                || pool[i].alias()
                || !shown[..k]
                    .iter()
                    .any(|&j| pool[j].display == pool[i].display)
            {
                continue;
            }
            // A reserved prefix can rank below the entire bounded terminal
            // queue. Backfill from the best unshown short, so a longer queue
            // cannot promote a weak terminal past better choices above i.
            if let Some(j) = (0..pool.len()).find(|&j| {
                !chosen[j]
                    && !pool[j].alias()
                    && pool[j].quality.route == Route::Short
                    && shown.iter().all(|&p| pool[p].display != pool[j].display)
            }) {
                chosen[i] = false;
                chosen[j] = true;
                shown[k] = j;
            }
        }
    }
    let mut items = vec![];
    let mut groups: [std::collections::VecDeque<Action>; 3] = Default::default();
    for (a, take) in pool.into_iter().zip(chosen) {
        if !take && gate && is_phrase(&a) {
            continue;
        }
        if take || a.flags.pin.is_some() {
            items.push(a)
        } else {
            groups[if a.alias() {
                2
            } else {
                usize::from(prefix(&a))
            }]
            .push_back(a)
        }
    }
    while groups.iter().any(|g| !g.is_empty()) {
        for g in &mut groups {
            items.extend(g.pop_front())
        }
    }
    // Preserve score order except that space must choose an ordinary
    // fallback ahead of a later-only phrase.
    let first_len = 5 - slots;
    if first_len >= 2
        && is_phrase(&items[0])
        && (items[0].quality.route == Route::PassLater
            || items[1].quality.route == Route::Pass && items[1].trusted_lexical_long())
    {
        items.swap(0, 1);
    }
    FrozenPage {
        stamp,
        first_len,
        next: None,
        items: items.into(),
    }
}
