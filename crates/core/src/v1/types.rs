use super::Contract;
use std::sync::Arc;
macro_rules! ids {
    ($($id:ident),*) => {
        $(
            #[derive(serde::Serialize,serde::Deserialize,Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash)]
            pub struct $id(pub u64);
        )*
    };
}
ids!(
    SchemeId,
    SylId,
    PieceId,
    AlignId,
    KeySeqId,
    ReadingSeqId,
    Scope,
    SourceId,
    BucketId,
    StateSchemaId,
    StateRef,
    Revision,
    Epoch,
    InstanceId,
    FocusId,
    BatchId,
    CommitId,
    ConnectionId,
    DocumentId,
    AnchorId,
    RequestId,
    PageId,
    ViewportGen,
    Cursor,
    ProfileId
);
pub type Digest = [u8; 32];
pub type TextId = Arc<str>;
pub type CommandId = Arc<str>;
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct RawPos(usize);
impl RawPos {
    pub fn new(raw: &str, i: usize) -> Option<Self> {
        raw.is_char_boundary(i).then_some(Self(i))
    }
    pub fn byte(self) -> usize {
        self.0
    }
}
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct RawRange(RawPos, RawPos);
impl RawRange {
    pub fn new(raw: &str, start: usize, end: usize) -> Option<Self> {
        (start <= end).then_some(Self(RawPos::new(raw, start)?, RawPos::new(raw, end)?))
    }
    pub fn start(self) -> RawPos {
        self.0
    }
    pub fn end(self) -> RawPos {
        self.1
    }
    pub fn slice(self, raw: &str) -> Option<&str> {
        raw.get(self.start().byte()..self.end().byte())
    }
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SplitConstraint {
    Any,
    Exact(Vec<RawPos>),
}
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VerifiedText(pub TextId, pub SourceId);
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum Goal {
    #[default]
    Compose,
    ToCut(RawPos),
    EnumerateReading,
    Readings {
        span: RawRange,
        split: SplitConstraint,
        after: Option<Cursor>,
    },
    BindReading {
        span: RawRange,
        text: VerifiedText,
        split: SplitConstraint,
    },
    Predict,
    Code,
    Trigger,
}
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Grant {
    pub epoch: Epoch,
    pub select: bool,
    pub context: bool,
    pub personal: bool,
    pub learn: bool,
    pub manage: bool,
    pub extensions: bool,
}
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct InputStamp {
    pub connection: ConnectionId,
    pub instance: InstanceId,
    pub focus: FocusId,
    pub document: DocumentId,
    pub revision: Revision,
    pub anchor: AnchorId,
    pub utf16_pos: u32,
    pub raw: TextId,
    pub cursor: usize,
    pub goal: Goal,
    pub context: Digest,
    pub grant: Grant,
    pub scheme: SchemeId,
    pub options: Digest,
    pub assets: Digest,
    pub brain: Digest,
    pub profile: ProfileId,
    pub scope: Scope,
    pub profile_revision: Revision,
    pub deletion: Epoch,
}
pub struct Options {
    pub digest: Digest,
}
pub struct Assets {
    pub digest: Digest,
    pub brain: Contract,
}
pub struct ProfileIndex {
    pub id: ProfileId,
}
#[derive(Clone)]
pub struct ProfileView<'a> {
    pub scope: Scope,
    pub revision: Revision,
    pub permission_epoch: Epoch,
    pub index: Option<&'a ProfileIndex>,
}
#[derive(Clone)]
pub struct AuthorizedContext<'a> {
    pub left: &'a str,
    pub right: &'a str,
}
#[derive(Clone)]
pub struct Query<'a> {
    pub raw: &'a str,
    pub cursor: RawPos,
    pub goal: Goal,
    pub scheme: SchemeId,
    pub context: AuthorizedContext<'a>,
    pub options: &'a Options,
    pub grant: Grant,
    pub assets: &'a Assets,
    pub profile: ProfileView<'a>,
    pub stamp: InputStamp,
}
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum Tier {
    Regular,
    AuditedAlias,
    Manual,
    Direct,
}
/// The sequence ID is useful for comparing paths, but is neither reversible
/// nor a stable profile key. Only the channel can supply the aligned spelling.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ReadingEvidence {
    pub id: ReadingSeqId,
    pub(super) aligned: Option<Arc<AlignedReading>>,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AlignedReading {
    pub scheme: SchemeId,
    pub typed: KeySeqId,
    pub rows: Box<[AlignedChar]>,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct AlignedChar {
    pub ch: char,
    pub syllable: TextId,
    /// Absolute end of the actual syllable, before separators or auxiliary keys.
    pub end: u8,
}
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Evidence {
    pub raw: RawRange,
    pub align: AlignId,
    pub typed: KeySeqId,
    pub reading: Option<ReadingEvidence>,
    pub scope: Scope,
    pub source: SourceId,
    pub tier: Tier,
    pub ambiguous: bool,
    pub may_auto_commit: bool,
}
pub type CutSet = Vec<RawPos>;
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChannelKind {
    Exact,
    Abbreviation,
    Fuzzy,
    Correction,
    Completion,
    Literal,
}
pub enum Label {
    Syllable(SylId),
    Emit(PieceId),
    Separator,
}
pub struct Edge {
    pub span: RawRange,
    pub label: Label,
    pub kind: ChannelKind,
    pub cost: i32,
    pub evidence: Evidence,
    pub legal_cuts: CutSet,
}
